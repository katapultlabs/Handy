import { test, expect, type Page } from "@playwright/test";

type Window = { dictations: number; words_fixed: number; learned: number };

const setStats = (page: Page, today: Window, week: Window) =>
  page.evaluate(
    (next) =>
      (
        window as unknown as { setStats: (s: unknown) => Promise<void> }
      ).setStats(next),
    { today, week },
  );

const zero = { dictations: 0, words_fixed: 0, learned: 0 };

test("the stats line says what Handy did, live, and flips to the week", async ({
  page,
}) => {
  await page.goto("/tests/fixtures/dictionary.html?stats=1");
  await expect(
    page.getByRole("button", { name: "How Vercel gets misheard" }),
  ).toBeVisible();
  const line = page.getByTestId("dictation-stats");
  // Nothing counted yet: no line at all.
  await expect(line).toHaveCount(0);

  // A dictation is counted: the line appears without a reload.
  await setStats(
    page,
    { dictations: 1, words_fixed: 1, learned: 0 },
    { dictations: 1, words_fixed: 1, learned: 0 },
  );
  await expect(line).toHaveText("Today: 1 dictation · 1 word fixed");

  await setStats(
    page,
    { dictations: 42, words_fixed: 9, learned: 1 },
    { dictations: 180, words_fixed: 31, learned: 4 },
  );
  await expect(line).toHaveText(
    "Today: 42 dictations · 9 words fixed · 1 learned",
  );
  await page.screenshot({
    path: "test-results/dictation-stats-today.png",
    clip: { x: 0, y: 0, width: 900, height: 260 },
  });

  await expect(line).toHaveAttribute("title", "Show this week");
  await line.click();
  await expect(line).toHaveText(
    "This week: 180 dictations · 31 words fixed · 4 learned",
  );
  await page.screenshot({
    path: "test-results/dictation-stats-week.png",
    clip: { x: 0, y: 0, width: 900, height: 260 },
  });
  await line.click();
  await expect(line).toContainText("Today: 42 dictations");
});

test("a quiet day shows the week; Experimental off shows nothing", async ({
  page,
}) => {
  await page.goto("/tests/fixtures/dictionary.html?stats=1");
  await expect(
    page.getByRole("button", { name: "How Vercel gets misheard" }),
  ).toBeVisible();
  const line = page.getByTestId("dictation-stats");
  await setStats(page, zero, { dictations: 12, words_fixed: 0, learned: 2 });
  await expect(line).toHaveText("This week: 12 dictations · 2 learned");
  await expect(line).toBeDisabled();

  await page.goto("/tests/fixtures/dictionary.html");
  await expect(
    page.getByRole("button", { name: "How Vercel gets misheard" }),
  ).toBeVisible();
  await setStats(page, { dictations: 3, words_fixed: 1, learned: 0 }, zero);
  await expect(line).toHaveCount(0);
});
