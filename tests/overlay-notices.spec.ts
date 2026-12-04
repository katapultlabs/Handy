import { expect, test, type Page } from "@playwright/test";

type FixtureCall = {
  command: string;
  payload?: Record<string, unknown>;
};

const fixtureCalls = (page: Page) =>
  page.evaluate(
    () =>
      (
        window as unknown as {
          overlayNoticeFixture: { calls: FixtureCall[] };
        }
      ).overlayNoticeFixture.calls,
  );

test.beforeEach(async ({ page }) => {
  await page.goto("/tests/fixtures/overlay-notices.html");
  await expect(
    page.getByText("Always replace catalyst with Katalyst?", { exact: true }),
  ).toBeVisible();
});

test("replays the current notice and acknowledges it only after render", async ({
  page,
}) => {
  await expect
    .poll(async () => await fixtureCalls(page))
    .toContainEqual({
      command: "acknowledge_correction_notice",
      payload: { token: 100 },
    });
  await expect(page.getByText("2 more", { exact: true })).toBeVisible();
});

test("discards a stale event snapshot after a newer revision", async ({
  page,
}) => {
  await page.evaluate(() =>
    (
      window as unknown as {
        overlayNoticeFixture: {
          publishFreshThenStale(): Promise<void>;
        };
      }
    ).overlayNoticeFixture.publishFreshThenStale(),
  );
  await expect(
    page.getByText("Always replace fresh phrase with Fresh Phrase?", {
      exact: true,
    }),
  ).toBeVisible();
  await expect(page.getByText("fresh phrase", { exact: false })).toBeVisible();
  await expect(page.getByText("catalyst", { exact: false })).toHaveCount(0);
});

test("handles every correction in a queued batch", async ({ page }) => {
  await page.getByRole("button", { name: "Always replace" }).click();
  await expect(
    page.getByText("Always replace sense again with Sensei Gen?", {
      exact: true,
    }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Ignore", exact: true }).click();
  await expect(
    page.getByRole("group", { name: "Learned: codexx → Codex" }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Next" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Dismiss" })).toBeVisible();
  await page.getByRole("button", { name: "Undo", exact: true }).click();
  await expect(page.locator(".learned-pill")).toHaveCount(0);

  const calls = await fixtureCalls(page);
  expect(
    calls.filter((call) => call.command === "act_on_correction_notice"),
  ).toEqual([
    {
      command: "act_on_correction_notice",
      payload: { token: 100, action: "accept" },
    },
    {
      command: "act_on_correction_notice",
      payload: { token: 101, action: "reject" },
    },
    {
      command: "act_on_correction_notice",
      payload: { token: 102, action: "undo" },
    },
  ]);
});

test("Next exposes the following notice without rejecting the pair", async ({
  page,
}) => {
  await page.getByRole("button", { name: "Next", exact: true }).click();
  await expect(
    page.getByText("Always replace sense again with Sensei Gen?", {
      exact: true,
    }),
  ).toBeVisible();
  const calls = await fixtureCalls(page);
  expect(calls).toContainEqual({
    command: "dismiss_correction_notice",
    payload: { token: 100 },
  });
  expect(
    calls.filter((call) => call.command === "act_on_correction_notice"),
  ).toHaveLength(0);
});

test("keeps a failed action visible with a retry error", async ({ page }) => {
  await page.goto("/tests/fixtures/overlay-notices.html?fail=accept");
  await expect(
    page.getByText("Always replace catalyst with Katalyst?", { exact: true }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Always replace" }).click();
  await expect(page.getByRole("alert")).toHaveText(
    "Could not save the correction. Please try again.",
  );
  await expect(
    page.getByText("Always replace catalyst with Katalyst?", { exact: true }),
  ).toBeVisible();
  await page.getByRole("button", { name: "Always replace" }).click();
  await expect(page.getByText("sense again", { exact: false })).toBeVisible();
});

test("suppresses a notice during recording and restores it afterward", async ({
  page,
}) => {
  await page.evaluate(() =>
    (
      window as unknown as {
        overlayNoticeFixture: {
          setRecording(recording: boolean): Promise<void>;
        };
      }
    ).overlayNoticeFixture.setRecording(true),
  );
  await expect(page.locator(".correction-card")).toHaveCount(0);
  await page.evaluate(() =>
    (
      window as unknown as {
        overlayNoticeFixture: {
          setRecording(recording: boolean): Promise<void>;
        };
      }
    ).overlayNoticeFixture.setRecording(false),
  );
  await expect(
    page.getByText("Always replace catalyst with Katalyst?", { exact: true }),
  ).toBeVisible();
  await expect
    .poll(async () => await fixtureCalls(page))
    .toContainEqual({
      command: "acknowledge_correction_notice",
      payload: { token: 1100 },
    });
  const calls = await fixtureCalls(page);
  expect(
    calls.filter(
      (call) =>
        call.command === "acknowledge_correction_notice" &&
        call.payload?.token === 1100,
    ),
  ).toHaveLength(1);
});

test("pauses expiry while the notice is hovered", async ({ page }) => {
  const card = page.locator(".correction-card");
  await card.hover();
  await expect
    .poll(async () => await fixtureCalls(page))
    .toContainEqual({
      command: "pause_correction_notice",
      payload: { token: 100, paused: true },
    });
  await page.mouse.move(0, 0);
  await expect
    .poll(async () => await fixtureCalls(page))
    .toContainEqual({
      command: "pause_correction_notice",
      payload: { token: 100, paused: false },
    });
});

test("a keyboard action does not leave the next notice paused", async ({
  page,
}) => {
  // The focused button goes away with its card, without a blur event.
  await page.goto("/tests/fixtures/overlay-notices.html?start=1");
  await page.mouse.move(0, 0);
  const accept = page.getByRole("button", { name: "Always replace" });
  await accept.focus();
  await page.keyboard.press("Enter");
  await expect(page.locator(".learned-pill")).toBeVisible();
  await expect
    .poll(async () => await fixtureCalls(page))
    .toContainEqual({
      command: "act_on_correction_notice",
      payload: { token: 101, action: "accept" },
    });
  await page.waitForTimeout(300);
  expect(await fixtureCalls(page)).not.toContainEqual({
    command: "pause_correction_notice",
    payload: { token: 102, paused: true },
  });
});

test("keeps actions and an error visible in the 560 by 112 native window", async ({
  page,
}) => {
  await page.setViewportSize({ width: 560, height: 112 });
  await page.goto("/tests/fixtures/overlay-notices.html?fail=accept");
  await page.getByRole("button", { name: "Always replace" }).click();
  await expect(page.getByRole("alert")).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Always replace" }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Ignore" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Next" })).toBeVisible();
  const bounds = await page.locator(".correction-card").boundingBox();
  expect(bounds).not.toBeNull();
  expect(bounds!.y).toBeGreaterThanOrEqual(0);
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(112);
  await page.screenshot({
    path: "test-results/correction-notice-560x112.png",
  });
});

test("keeps long correction pairs scrollable and actions reachable", async ({
  page,
}) => {
  await page.setViewportSize({ width: 560, height: 112 });
  await page.goto("/tests/fixtures/overlay-notices.html?long=1");
  await expect(
    page.getByRole("button", { name: "Always replace" }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Ignore" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Next" })).toBeVisible();
  const dimensions = await page
    .locator(".correction-copy")
    .evaluate((element) => ({
      clientHeight: element.clientHeight,
      scrollHeight: element.scrollHeight,
      tabIndex: (element as HTMLElement).tabIndex,
    }));
  expect(dimensions.scrollHeight).toBeGreaterThan(dimensions.clientHeight);
  expect(dimensions.tabIndex).toBe(0);
  const bounds = await page.locator(".correction-card").boundingBox();
  expect(bounds).not.toBeNull();
  expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(112);
});

const actions = async (page: Page) =>
  (await fixtureCalls(page)).filter(
    (call) => call.command === "act_on_correction_notice",
  );

// Freezes every CSS animation at `ms` after the notice appeared, so a
// screenshot shows one exact moment of the motion.
const freezeAnimationsAt = (page: Page, ms: number) =>
  page.evaluate((time) => {
    for (const animation of document.getAnimations()) {
      animation.pause();
      animation.currentTime = time;
    }
  }, ms);

const computed = (page: Page, selector: string, property: string) =>
  page
    .locator(selector)
    .evaluate(
      (element, name) => getComputedStyle(element).getPropertyValue(name),
      property,
    );

test.describe("ask notice", () => {
  test("without a guard language offers only replace and ignore", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 560, height: 112 });
    await page.goto("/tests/fixtures/overlay-notices.html");
    await expect(
      page.getByRole("button", { name: "Always replace" }),
    ).toBeVisible();
    await expect(page.getByRole("button", { name: /^Always in/ })).toHaveCount(
      0,
    );
    await expect(
      page.getByRole("button", { name: "Always replace" }),
    ).toHaveClass(/primary/);
    await freezeAnimationsAt(page, 2_000);
    await page.screenshot({ path: "test-results/notice-ask.png" });
  });

  test("with a guard language offers the guarded option first", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 560, height: 112 });
    await page.goto("/tests/fixtures/overlay-notices.html?start=1");
    const guarded = page.getByRole("button", { name: "Always in English" });
    await expect(guarded).toBeVisible();
    await expect(guarded).toHaveClass(/primary/);
    await expect(
      page.getByRole("button", { name: "Always replace" }),
    ).not.toHaveClass(/primary/);
    await expect(page.getByRole("button", { name: "Ignore" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Next" })).toBeVisible();
    const bounds = await page.locator(".correction-card").boundingBox();
    expect(bounds).not.toBeNull();
    expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(112);
    await freezeAnimationsAt(page, 2_000);
    await page.screenshot({ path: "test-results/notice-ask-guarded.png" });

    await guarded.click();
    expect(await actions(page)).toEqual([
      {
        command: "act_on_correction_notice",
        payload: { token: 101, action: "accept_in_language" },
      },
    ]);
  });

  test("names the guard language in the interface language", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 560, height: 112 });
    await page.goto("/tests/fixtures/overlay-notices.html?start=1&ui=es");
    await expect(
      page.getByRole("button", { name: "Siempre en inglés" }),
    ).toBeVisible();
    await freezeAnimationsAt(page, 2_000);
    await page.screenshot({ path: "test-results/notice-ask-guarded-es.png" });
  });
});

test.describe("learned notice", () => {
  test.beforeEach(async ({ page }) => {
    await page.setViewportSize({ width: 560, height: 112 });
    await page.goto("/tests/fixtures/overlay-notices.html?start=2");
    await expect(
      page.getByRole("group", { name: "Learned: codexx → Codex" }),
    ).toBeVisible();
  });

  test("morphs the misheard word into the right one, then checks", async ({
    page,
  }) => {
    // Before the swap: the misheard word, struck through, check still a ring.
    await freezeAnimationsAt(page, 560);
    expect(Number(await computed(page, ".lwrong", "opacity"))).toBe(1);
    expect(Number(await computed(page, ".lright", "opacity"))).toBe(0);
    await page.screenshot({ path: "test-results/notice-learned-1-struck.png" });

    // Mid-swap: one word lifts away while the other settles.
    await freezeAnimationsAt(page, 800);
    const wrongMid = Number(await computed(page, ".lwrong", "opacity"));
    const rightMid = Number(await computed(page, ".lright", "opacity"));
    expect(wrongMid).toBeGreaterThan(0);
    expect(wrongMid).toBeLessThan(1);
    expect(rightMid).toBeGreaterThan(0);
    expect(rightMid).toBeLessThan(1);
    await page.screenshot({ path: "test-results/notice-learned-2-swap.png" });

    // Done: only the right word, and the check fully drawn.
    await freezeAnimationsAt(page, 2_000);
    expect(Number(await computed(page, ".lwrong", "opacity"))).toBe(0);
    expect(Number(await computed(page, ".lright", "opacity"))).toBe(1);
    expect(
      parseFloat(await computed(page, ".lcheck path", "stroke-dashoffset")),
    ).toBe(0);
    const bounds = await page.locator(".learned-pill").boundingBox();
    expect(bounds).not.toBeNull();
    expect(bounds!.height).toBeLessThanOrEqual(40);
    expect(bounds!.y + bounds!.height).toBeLessThanOrEqual(112);
    await page.screenshot({ path: "test-results/notice-learned-3-done.png" });
  });

  test("Undo sends undo once", async ({ page }) => {
    await page.getByRole("button", { name: "Undo", exact: true }).click();
    await expect(page.locator(".learned-pill")).toHaveCount(0);
    expect(await actions(page)).toEqual([
      {
        command: "act_on_correction_notice",
        payload: { token: 102, action: "undo" },
      },
    ]);
  });

  test("a click on the word does not undo", async ({ page }) => {
    // Only the Undo button undoes: a click meant to dismiss must not
    // throw away a good rule.
    await page.locator(".lmorph").click();
    await expect(page.locator(".learned-pill")).toHaveCount(1);
    expect(await actions(page)).toEqual([]);
  });

  test("Dismiss closes the pill without undoing", async ({ page }) => {
    await page.getByRole("button", { name: "Dismiss" }).click();
    await expect(page.locator(".learned-pill")).toHaveCount(0);
    expect(await actions(page)).toEqual([]);
    expect(await fixtureCalls(page)).toContainEqual({
      command: "dismiss_correction_notice",
      payload: { token: 102 },
    });
  });

  test("pauses expiry while hovered", async ({ page }) => {
    await page.locator(".learned-pill").hover();
    await expect
      .poll(async () => await fixtureCalls(page))
      .toContainEqual({
        command: "pause_correction_notice",
        payload: { token: 102, paused: true },
      });
  });

  test("keeps a failed undo visible with a retry error", async ({ page }) => {
    await page.goto("/tests/fixtures/overlay-notices.html?start=2&fail=undo");
    await page.getByRole("button", { name: "Undo", exact: true }).click();
    await expect(page.getByRole("alert")).toHaveText(
      "Could not save the correction. Please try again.",
    );
    await freezeAnimationsAt(page, 2_000);
    await page.screenshot({ path: "test-results/notice-learned-error.png" });
    await page.getByRole("button", { name: "Undo", exact: true }).click();
    await expect(page.locator(".learned-pill")).toHaveCount(0);
  });
});

test("learned notice crossfades when motion is reduced", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.setViewportSize({ width: 560, height: 112 });
  await page.goto("/tests/fixtures/overlay-notices.html?start=2");
  await expect(page.locator(".learned-pill")).toBeVisible();
  expect(await computed(page, ".lright", "animation-name")).toBe("lfade-in");
  expect(await computed(page, ".lright", "filter")).toBe("none");
  expect(
    await page
      .locator(".lwrong")
      .evaluate((element) => getComputedStyle(element, "::after").display),
  ).toBe("none");
  await freezeAnimationsAt(page, 620);
  await page.screenshot({
    path: "test-results/notice-learned-reduced-motion.png",
  });
  await freezeAnimationsAt(page, 2_000);
  expect(Number(await computed(page, ".lright", "opacity"))).toBe(1);
  expect(Number(await computed(page, ".lwrong", "opacity"))).toBe(0);
});

test("learned and guarded notices in dark mode", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await page.setViewportSize({ width: 560, height: 112 });
  await page.goto("/tests/fixtures/overlay-notices.html?start=2");
  await expect(page.locator(".learned-pill")).toBeVisible();
  await freezeAnimationsAt(page, 2_000);
  await page.screenshot({ path: "test-results/notice-learned-dark.png" });
  await page.goto("/tests/fixtures/overlay-notices.html?start=1");
  await expect(
    page.getByRole("button", { name: "Always in English" }),
  ).toBeVisible();
  await freezeAnimationsAt(page, 2_000);
  await page.screenshot({ path: "test-results/notice-ask-guarded-dark.png" });
});
