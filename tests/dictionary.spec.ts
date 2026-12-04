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
  // One item per change: the window never sends its copy of the list.
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    edit: {
      kind: "add",
      rule: { from: "Bercel", to: "Vercel", match_case: false },
    },
  });
  await expect(
    page.getByRole("button", { name: "Remove Bercel" }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Remove Bersel" }).click();
  await field.press("Escape");
  await expect(chip(page, "Vercel")).toHaveAttribute("aria-expanded", "false");
  await expect(chip(page, "Vercel")).toContainText("1");
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    edit: {
      kind: "remove",
      rule: { from: "Bersel", to: "vercel", match_case: false },
    },
  });
});

test("accepting a suggestion confirms it; the backend writes the rule", async ({
  page,
}) => {
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(3);
  await page
    .getByRole("button", { name: "Always replace catalyst with Katalyst" })
    .click();
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(2);
  expect(await lastPayload(page, "confirm_dictionary_entry")).toEqual({
    id: 2,
  });

  await page
    .getByRole("button", { name: "Ignore sense again → sense" })
    .click();
  await expect(
    page.getByRole("button", { name: /^Always replace / }),
  ).toHaveCount(1);
  expect(await callsOf(page, "confirm_dictionary_entry")).toHaveLength(1);
  expect(await callsOf(page, "reject_dictionary_entry")).toHaveLength(1);
  // The learner owns rule writes: the window never writes them itself.
  expect(await callsOf(page, "update_word_replacements")).toHaveLength(0);
  expect(await callsOf(page, "update_custom_words")).toHaveLength(0);
});

test("a rule edits in place; its options hide behind a disclosure", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Edit Maine → main" }).click();
  const to = page.getByRole("textbox", { name: "Replace with" }).nth(1);
  await to.fill("Main Street");
  await to.press("Enter");
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    edit: {
      kind: "replace",
      old: { from: "Maine", to: "main", match_case: false },
      new: { from: "Maine", to: "Main Street", match_case: false },
    },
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
    edit: { kind: "replace", new: { from: "Maine", match_case: true } },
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

test("Enter never saves a deletion; the button says it removes the word", async ({
  page,
}) => {
  const from = page.getByRole("textbox", { name: "Word to find" });
  const to = page.getByRole("textbox", { name: "Replace with" });
  await from.fill("um");
  await from.press("Enter");
  // Enter with a blank target moves to it instead of saving.
  await expect(to).toBeFocused();
  await to.press("Enter");
  expect(await callsOf(page, "update_word_replacements")).toHaveLength(0);
  const removeWord = page.getByRole("button", { name: "Remove word" });
  await removeWord.click();
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    edit: { kind: "add", rule: { from: "um", to: "", match_case: false } },
  });
  // With a target, Enter adds and the button reads "Add".
  await from.fill("Bostn");
  await to.fill("Boston");
  await expect(page.getByRole("button", { name: "Add" }).last()).toBeVisible();
  await to.press("Enter");
  expect(await lastPayload(page, "update_word_replacements")).toEqual({
    edit: {
      kind: "add",
      rule: { from: "Bostn", to: "Boston", match_case: false },
    },
  });
});

test("an edit cannot clear a rule's target into a deletion", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Edit Maine → main" }).click();
  const to = page.getByRole("textbox", { name: "Replace with" }).nth(1);
  await to.fill("");
  await to.press("Enter");
  await expect(page.getByRole("button", { name: "Save" })).toBeDisabled();
  expect(await callsOf(page, "update_word_replacements")).toHaveLength(0);
});

test("apostrophes and quotes inside a word stay", async ({ page }) => {
  const word = page.getByPlaceholder("Add a word");
  await word.fill('"O\'Neil"');
  await word.press("Enter");
  expect(await lastPayload(page, "update_custom_words")).toEqual({
    edit: { kind: "add", word: "O'Neil" },
  });
  await expect(chip(page, "O'Neil")).toBeVisible();
});

test("a change the backend refuses shows an error and reloads the lists", async ({
  page,
}) => {
  // Another window removed Maine meanwhile.
  await page.evaluate(() =>
    (
      window as unknown as { editRulesElsewhere: (edit: unknown) => unknown }
    ).editRulesElsewhere({
      kind: "remove",
      rule: { from: "Maine", to: "main", match_case: false },
    }),
  );
  await page
    .getByRole("button", { name: "Remove replacement Maine → main" })
    .click();
  await expect
    .poll(() =>
      page.evaluate(() =>
        (window as unknown as { localNotices: () => string[] }).localNotices(),
      ),
    )
    .toContain("Could not save the correction. Please try again.");
  // Reloaded from the backend: Maine is gone, nothing was rolled back.
  await expect(
    page.getByRole("button", { name: "Edit Maine → main" }),
  ).toHaveCount(0);
});
