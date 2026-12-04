import { test, expect, type Locator, type Page } from "@playwright/test";

type Call = { command: string; payload: Record<string, unknown> | undefined };

const callsOf = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { playgroundCalls: Call[] }).playgroundCalls.filter(
        (call) => call.command === name,
      ),
    command,
  );

const dictate = (page: Page, heard: string) =>
  page.evaluate(
    (text) =>
      (
        window as unknown as { sendDictation: (t: unknown) => Promise<void> }
      ).sendDictation({
        heard: text,
        text,
        language: "en",
        changes: [],
        ai: false,
      }),
    heard,
  );

/** Selects `word` in the box, so typing replaces it. */
const select = (page: Page, word: string) =>
  page.getByLabel("Dictation playground").evaluate((el, w) => {
    const input = el as HTMLTextAreaElement;
    const at = input.value.indexOf(w);
    input.focus();
    input.setSelectionRange(at, at + w.length);
  }, word);

// The word sits under the textarea, so point at it instead of hovering it.
const pointAt = async (page: Page, target: Locator) => {
  const box = await target.boundingBox();
  if (!box) throw new Error("no box");
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
};

test.beforeEach(async ({ page }) => {
  await page.goto("/tests/fixtures/playground.html");
  await expect(page.getByText("Your words")).toBeVisible();
});

test("a dictation lands at the caret with its changes highlighted", async ({
  page,
}) => {
  const box = page.getByLabel("Dictation playground");
  await expect(box).toHaveAttribute(
    "placeholder",
    "Click here and dictate. Then fix anything Handy got wrong.",
  );
  await box.focus();
  await expect(page.getByText("Dictation lands here")).toBeVisible();
  expect(await callsOf(page, "playground_set_active")).toContainEqual({
    command: "playground_set_active",
    payload: { active: true },
  });

  await dictate(page, "we shipped the catalyst build today");
  await expect(box).toHaveValue("we shipped the Katalyst build today");
  const mark = page.locator("[data-mark]");
  await expect(mark).toHaveText("Katalyst");
  await expect(mark).toHaveAttribute("data-why", "form");
  expect(await callsOf(page, "bench_apply_traced")).toEqual([
    {
      command: "bench_apply_traced",
      payload: {
        sandbox: "playground",
        heard: "we shipped the catalyst build today",
        language: "en",
      },
    },
  ]);
  // Mid-morph: the heard word lifts away as the written word settles.
  await page.waitForTimeout(450);
  await page.screenshot({ path: "test-results/playground-morph.png" });
  await page.screenshot({
    path: "test-results/playground-arrival.png",
    animations: "disabled",
  });

  // Hover shows where the change came from.
  await pointAt(page, mark);
  const tip = page.getByRole("tooltip");
  await expect(tip).toContainText("catalyst");
  await expect(tip).toContainText("Katalyst");
  await expect(tip).toContainText("Sounds like one of your words");
  await page.screenshot({
    path: "test-results/playground-tooltip.png",
    animations: "disabled",
  });

  // So does the caret inside the word, for the keyboard.
  await page.mouse.move(0, 0);
  await expect(tip).toHaveCount(0);
  await box.evaluate((el) => {
    const input = el as HTMLTextAreaElement;
    input.setSelectionRange(16, 16);
  });
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("tooltip")).toContainText("Sounds like");
  await expect(box).toHaveAttribute("aria-describedby", "playground-tip");

  // A second dictation goes where the caret is, as its own words.
  await box.evaluate((el) => {
    const input = el as HTMLTextAreaElement;
    input.setSelectionRange(input.value.length, input.value.length);
  });
  await dictate(page, "and it works");
  await expect(box).toHaveValue(
    "we shipped the Katalyst build today and it works",
  );
  await expect(page.locator("[data-mark]")).toHaveCount(1);

  await box.blur();
  expect(await callsOf(page, "playground_set_active")).toContainEqual({
    command: "playground_set_active",
    payload: { active: false },
  });
});

test("a sound-alike change names the word it sounds like", async ({ page }) => {
  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "we deploy on VRCL now");
  await expect(box).toHaveValue("we deploy on Vercel now");
  const mark = page.locator("[data-mark]");
  await expect(mark).toHaveAttribute("data-why", "sound");
  await pointAt(page, mark);
  const tip = page.getByRole("tooltip");
  await expect(tip).toContainText("VRCL");
  await expect(tip).toContainText("Sounds like Vercel");
});

test("a fix shows in the feed, then teaches a rule that can be undone", async ({
  page,
}) => {
  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "ask vurcell about it");
  await expect(box).toHaveValue("ask vurcell about it");

  await select(page, "vurcell");
  await page.keyboard.type("Vercel");
  // A pause in typing sends the fix to the learner.
  const feed = page.getByRole("list", { name: "What Handy did" });
  await expect(feed).toContainText(
    "Noted. Fix it once more and Handy will learn it.",
  );
  const first = (await callsOf(page, "bench_observe"))[0];
  expect(first.payload).toMatchObject({
    sandbox: "playground",
    original: "ask vurcell about it",
    corrected: "ask Vercel about it",
    source: "capture",
    close: "idle",
    language: "en",
  });

  // The why is one click away.
  await feed.getByRole("button", { name: "Why?" }).click();
  await expect(feed).toContainText("vurcell is a real word too");

  // The same fix in a new dictation is a second sighting.
  await box.evaluate((el) => {
    const input = el as HTMLTextAreaElement;
    input.setSelectionRange(input.value.length, input.value.length);
  });
  await dictate(page, "and vurcell again");
  await select(page, "vurcell");
  await page.keyboard.type("Vercel");
  await expect(feed).toContainText(
    "Learned vurcell → Vercel. Next time it's automatic.",
  );
  const calls = await callsOf(page, "bench_observe");
  const second = calls[calls.length - 1].payload!;
  expect(second.dictationId).not.toEqual(first.payload!.dictationId);
  await expect(
    page.getByRole("listitem").filter({ hasText: "vurcell → Vercel" }).first(),
  ).toBeVisible();
  await page.screenshot({
    path: "test-results/playground-learned.png",
    fullPage: true,
    animations: "disabled",
  });

  await feed.getByRole("button", { name: "Undo" }).click();
  expect((await callsOf(page, "bench_act"))[0].payload).toEqual({
    sandbox: "playground",
    pairId: 7,
    action: "undo",
  });
  await expect(feed).toContainText("Undone.");
});

test("Keep asks inline, then copies; Start over resets the practice copy", async ({
  page,
}) => {
  const keep = page.getByRole("button", { name: "Keep what it learned" });
  await expect(keep).toBeDisabled();

  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "ask vurcell");
  await select(page, "vurcell");
  await page.keyboard.type("Vercel");
  await expect(page.getByText("Noted.")).toBeVisible();
  await box.evaluate((el) => {
    const input = el as HTMLTextAreaElement;
    input.setSelectionRange(input.value.length, input.value.length);
  });
  await dictate(page, "then vurcell");
  await select(page, "vurcell");
  await page.keyboard.type("Vercel");
  await expect(page.getByText(/^Learned vurcell/)).toBeVisible();

  await expect(keep).toBeEnabled();
  await keep.click();
  await expect(
    page.getByText("Add 1 new item to your real list?"),
  ).toBeVisible();
  expect(await callsOf(page, "bench_keep")).toHaveLength(0);
  await page.getByRole("button", { name: "Add to my list" }).click();
  await expect(page.getByText(/^Kept 1 item/)).toBeVisible();
  expect(await callsOf(page, "bench_keep")).toHaveLength(1);
  await expect(keep).toBeDisabled();

  const resets = (await callsOf(page, "bench_reset")).length;
  await page.getByRole("button", { name: "Start over" }).click();
  const after = await callsOf(page, "bench_reset");
  expect(after).toHaveLength(resets + 1);
  expect(after[after.length - 1].payload).toEqual({
    sandbox: "playground",
    seedFromSettings: true,
  });
  await expect(box).toHaveValue("");
});

test("a chip's × removes it from the practice copy only", async ({ page }) => {
  await page
    .getByRole("button", { name: "Remove Vercel from the practice copy" })
    .click();
  expect((await callsOf(page, "bench_remove_word"))[0].payload).toEqual({
    sandbox: "playground",
    word: "Vercel",
  });
  await expect(
    page.getByRole("listitem").filter({ hasText: /^Vercel$/ }),
  ).toHaveCount(0);
  expect(await callsOf(page, "update_custom_words")).toHaveLength(0);
});

test("dark mode screenshot", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "the catalyst team ships");
  await pointAt(page, page.locator("[data-mark]"));
  await expect(page.getByRole("tooltip")).toBeVisible();
  await page.screenshot({
    path: "test-results/playground-dark.png",
    animations: "disabled",
  });
});

test("a question shows the overlay's choices inline", async ({ page }) => {
  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "call con today");
  await select(page, "con");
  await page.keyboard.type("Kon");
  const feed = page.getByRole("list", { name: "What Handy did" });
  await expect(feed).toContainText("Always write Kon when you say con?");
  await expect(feed.getByRole("button", { name: "Yes, fix it" })).toBeVisible();
  await expect(
    feed.getByRole("button", { name: "Only in English" }),
  ).toBeVisible();
  await page.screenshot({
    path: "test-results/playground-question.png",
    animations: "disabled",
  });
  await feed.getByRole("button", { name: "Ignore" }).click();
  expect((await callsOf(page, "bench_act"))[0].payload).toEqual({
    sandbox: "playground",
    pairId: 9,
    action: "reject",
  });
  await expect(feed).toContainText("OK. Handy will leave con alone.");
});

test("the view switch shows what I said, marks what changed, and keeps edits", async ({
  page,
}) => {
  const box = page.getByLabel("Dictation playground");
  const said = page.getByRole("button", { name: "What I said" });
  const wrote = page.getByRole("button", { name: "What Handy wrote" });
  // Nothing dictated yet: nothing to switch.
  await expect(said).toHaveCount(0);

  await box.focus();
  await dictate(page, "the catalyst build has a vurcell bug");
  await expect(box).toHaveValue("the Katalyst build has a vurcell bug");
  await expect(wrote).toHaveAttribute("aria-pressed", "true");

  // An edit of the person's own, then the raw view.
  await select(page, "bug");
  await page.keyboard.type("fix");
  await said.click();
  await expect(said).toHaveAttribute("aria-pressed", "true");
  const heard = page.getByTestId("playground-heard");
  await expect(heard).toBeVisible();
  await expect(heard).toContainText("the catalyst build has a vurcell bug");
  // The changed word is marked on the heard side; the missed one is not.
  const marked = heard.locator("mark");
  await expect(marked).toHaveCount(1);
  await expect(marked).toHaveText("catalyst");
  await expect(marked).toHaveAttribute("title", "Handy wrote “Katalyst”");
  // Read-only: the editable text is out of reach.
  await expect(box).toHaveAttribute("readonly", "");
  await page.keyboard.type("zzz");
  await expect(box).toHaveValue("the Katalyst build has a vurcell fix");
  await page.waitForTimeout(260);
  await expect(box).toHaveCSS("opacity", "0");
  await page.screenshot({
    path: "test-results/playground-heard.png",
    animations: "disabled",
  });

  // Back to the written text, edits intact and editable again.
  await wrote.click();
  await expect(box).toHaveValue("the Katalyst build has a vurcell fix");
  await expect(box).not.toHaveAttribute("readonly", "");
  await expect(heard).toBeHidden();
  await expect(page.locator("[data-mark]")).toHaveText("Katalyst");
  await page.waitForTimeout(260);
  await page.screenshot({
    path: "test-results/playground-wrote.png",
    animations: "disabled",
  });

  // A new dictation while the raw view shows lands in the written text.
  await said.click();
  await box.evaluate((el) => {
    const input = el as HTMLTextAreaElement;
    input.setSelectionRange(input.value.length, input.value.length);
  });
  await dictate(page, "and more");
  await expect(wrote).toHaveAttribute("aria-pressed", "true");
  await expect(box).toHaveValue(
    "the Katalyst build has a vurcell fix and more",
  );
});

test("the view switch respects reduced motion", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto("/tests/fixtures/playground.html");
  const box = page.getByLabel("Dictation playground");
  await box.focus();
  await dictate(page, "the catalyst build");
  await page.getByRole("button", { name: "What I said" }).click();
  const duration = await page
    .getByTestId("playground-heard")
    .evaluate((el) => getComputedStyle(el).transitionDuration);
  expect(duration.split(",").every((d) => parseFloat(d) === 0)).toBe(true);
});
