import { test, expect, type Page } from "@playwright/test";

type Call = { command: string; payload: Record<string, unknown> | undefined };

const callsOf = (page: Page, command: string) =>
  page.evaluate(
    (name) =>
      (window as unknown as { labCalls: Call[] }).labCalls.filter(
        (call) => call.command === name,
      ),
    command,
  );

const lastPayload = async (page: Page, command: string) => {
  const calls = await callsOf(page, command);
  return calls[calls.length - 1]?.payload;
};

test.beforeEach(async ({ page }) => {
  await page.goto("/tests/fixtures/correction-lab.html");
  await expect(page.getByText("Nothing learned yet")).toBeVisible();
});

test("observe, read the gate trail, undo, and try a sentence", async ({
  page,
}) => {
  const lab = page.getByTestId("correction-lab");
  await lab.getByRole("button", { name: "Name fix" }).click();
  await expect(page.getByLabel("Handy wrote")).toHaveValue(
    "we shipped the catalyst build today",
  );
  await expect(page.getByLabel("You corrected it to")).toHaveValue(
    "we shipped the Katalyst build today",
  );
  await lab.getByRole("radio", { name: "Capture" }).click();
  await lab.getByRole("radio", { name: "History" }).click();
  await lab.getByRole("button", { name: "Observe", exact: true }).click();

  expect(await lastPayload(page, "bench_observe")).toEqual({
    sandbox: "lab",
    original: "we shipped the catalyst build today",
    corrected: "we shipped the Katalyst build today",
    source: "history",
    dictationId: "lab-1",
    language: "en",
    close: null,
  });
  const pair = page.getByTestId("bench-pair");
  await expect(pair).toContainText("catalyst → Katalyst");
  await expect(pair.locator("[data-state=active]")).toHaveText("Active");
  await expect(pair).toContainText("Cut-off word");
  await expect(pair).toContainText("Added to Custom Words: Katalyst");
  await expect(pair.getByTestId("notice-preview")).toContainText(
    "Learned: catalyst → Katalyst",
  );

  const sandboxRow = page.getByTestId("bench-row");
  await expect(sandboxRow).toContainText("catalyst → Katalyst");
  await sandboxRow.getByRole("button", { name: "Undo" }).click();
  expect(await lastPayload(page, "bench_act")).toEqual({
    sandbox: "lab",
    pairId: 1,
    action: "undo",
  });
  await expect(sandboxRow.locator("[data-state=rejected]")).toBeVisible();

  await page.getByLabel("Try a sentence").fill("the catalyst is ready");
  await page.getByRole("button", { name: "Apply" }).click();
  const output = page.getByTestId("bench-output");
  await expect(output).toContainText("the Katalyst is ready");
  await expect(output.locator("mark")).toHaveText("Katalyst");
  await page.screenshot({
    path: "test-results/correction-lab.png",
    fullPage: true,
  });
});

test("a dropped edit shows the gate that stopped it", async ({ page }) => {
  await page.getByRole("button", { name: "Mid-edit cut" }).click();
  await page.getByRole("button", { name: "Observe", exact: true }).click();
  const pair = page.getByTestId("bench-pair");
  await expect(pair.locator("[data-state=dropped]")).toHaveText("Dropped");
  await expect(pair.getByText("cut_start").first()).toBeVisible();
  await expect(page.getByTestId("notice-preview")).toHaveCount(0);
});

test("a first sighting is held or offered and shows the person nothing", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Name over a common word" }).click();
  await page.getByRole("radio", { name: "Capture" }).click();
  await page.getByRole("button", { name: "Observe", exact: true }).click();
  const pair = page.getByTestId("bench-pair");
  await expect(pair.locator("[data-state=held_ask]")).toHaveText(
    "Held, asks on repeat",
  );
  await expect(pair.getByTestId("bench-sees")).toHaveText(
    "Person sees: Nothing",
  );
  await expect(pair).toContainText("Target");
  await expect(page.getByTestId("notice-preview")).toHaveCount(0);

  await page.getByRole("button", { name: "Ordinary word (History)" }).click();
  await page.getByRole("radio", { name: "History" }).click();
  await page.getByRole("button", { name: "Observe", exact: true }).click();
  await expect(pair.locator("[data-state=offer]")).toHaveText("Offered");
  await expect(pair.getByTestId("bench-sees")).toHaveAttribute(
    "data-sees",
    "offer",
  );
  expect(await lastPayload(page, "bench_observe")).toMatchObject({
    source: "history",
    close: null,
  });
});

test("a new dictation changes the id; capture replays its snapshots", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Observe", exact: true }).click();
  await page.getByLabel("New dictation").check();
  await page.getByRole("button", { name: "Observe", exact: true }).click();
  expect(await lastPayload(page, "bench_observe")).toMatchObject({
    dictationId: "lab-2",
  });
  await expect(page.getByLabel("New dictation")).not.toBeChecked();

  await page.getByRole("button", { name: "Add snapshot" }).click();
  await expect(page.getByText("Snapshots: 1")).toBeVisible();
  await page.getByRole("radio", { name: "Idle (30 s)" }).click();
  await page.getByRole("button", { name: "Replay" }).click();
  expect(await lastPayload(page, "bench_capture")).toEqual({
    sandbox: "lab",
    snapshots: ["we shipped the Katalyst build today"],
    close: "idle",
    pasted: "we shipped the catalyst build today",
    dictationId: "lab-2",
    language: null,
  });
  await expect(page.getByTestId("capture-replay")).toContainText(
    "Learned when the anchor closed",
  );
  // The rules on the whole reading show, and the one that held the pair
  // says why.
  await expect(page.getByTestId("observation-rules")).toContainText(
    "in_progress",
  );

  await page.getByRole("button", { name: "Reset", exact: true }).click();
  expect(await lastPayload(page, "bench_reset")).toEqual({
    sandbox: "lab",
    seedFromSettings: false,
  });
  await expect(page.getByText("Nothing learned yet")).toBeVisible();
});
