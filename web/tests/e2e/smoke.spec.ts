import { createHash } from "node:crypto";
import { type Browser, expect, type Page, test } from "@playwright/test";
import {
  BUZZ_ANDROID_PLAY_STORE_URL,
  BUZZ_IOS_APP_STORE_URL,
  BUZZ_RELEASES_URL,
} from "../../src/shared/lib/buzz-download";

test("home page loads with Buzz branding", async ({ page }) => {
  await page.goto("/");
  await expect(
    page.getByRole("main").getByRole("img", { name: "Buzz" }),
  ).toBeVisible();
});

test("home page shows repositories section", async ({ page }) => {
  await page.goto("/");
  await expect(page.getByText("Repositories")).toBeVisible();
});

test("invite requires age and legal consent before opening Buzz", async ({
  page,
}) => {
  await page.route("**/api/join-policy", async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        policy: {
          terms_markdown: "# Terms",
          privacy_markdown: "# Privacy",
          age_attestation_required: true,
          version: "policy-v1",
        },
      }),
    });
  });
  await page.route("https://api.github.com/**", async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      headers: { "Access-Control-Allow-Origin": "*" },
      body: JSON.stringify([
        { draft: false, prerelease: true, assets: [] },
        {
          draft: false,
          prerelease: true,
          assets: [
            {
              name: "Buzz_0.4.9_aarch64.dmg",
              browser_download_url:
                "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_aarch64.dmg",
            },
            {
              name: "Buzz_0.4.9_x86_64.AppImage",
              browser_download_url:
                "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_x86_64.AppImage",
            },
            {
              name: "Buzz_0.4.9_x64_unsigned.exe",
              browser_download_url:
                "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_x64_unsigned.exe",
            },
          ],
        },
      ]),
    });
  });
  await page.goto("/invite/demo-code");

  await expect(
    page.getByRole("link", { name: "Download Buzz" }),
  ).toHaveAttribute(
    "href",
    "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_x64_unsigned.exe",
  );
  await expect(page.getByRole("link", { name: "Browse releases" })).toHaveCount(
    0,
  );

  const ageConfirmation = page.getByLabel("I am 18 years of age or older.");
  const agreementConfirmation = page.getByLabel(
    "I agree to the Buzz Terms of Service and Privacy Policy.",
  );
  const acceptInvite = page.getByRole("button", {
    name: "Accept invite in Buzz",
  });

  await expect(ageConfirmation).toBeVisible();
  await expect(agreementConfirmation).toBeVisible();
  await expect(acceptInvite).toBeDisabled();

  const termsLink = page.getByRole("button", { name: "Terms of Service" });
  const privacyLink = page.getByRole("button", { name: "Privacy Policy" });
  await expect(termsLink).toHaveCSS("text-decoration-line", "none");
  await expect(privacyLink).toHaveCSS("text-decoration-line", "none");
  await termsLink.hover();
  await expect(termsLink).toHaveCSS("text-decoration-line", "underline");
  await page.mouse.move(0, 0);
  await privacyLink.hover();
  await expect(privacyLink).toHaveCSS("text-decoration-line", "underline");

  await page
    .locator("label")
    .filter({ hasText: "I am 18 years of age or older." })
    .click();
  await expect(ageConfirmation).toBeChecked();
  await expect(acceptInvite).toBeDisabled();
  await page
    .locator("label")
    .filter({
      hasText: "I agree to the Buzz Terms of Service and Privacy Policy.",
    })
    .click({ position: { x: 8, y: 8 } });
  await expect(agreementConfirmation).toBeChecked();
  await expect(acceptInvite).toBeEnabled();

  const consentBox = await page
    .getByTestId("invite-join-policy-notice")
    .boundingBox();
  const acceptButtonBox = await acceptInvite.boundingBox();
  expect(consentBox?.y).toBeLessThan(acceptButtonBox?.y ?? 0);
  expect(consentBox?.width).toBe(acceptButtonBox?.width);
});

test("invite can enroll a NIP-07 identity for browser access", async ({
  page,
}) => {
  const pubkey = "ab".repeat(32);
  await page.addInitScript((extensionPubkey) => {
    (
      window as Window & {
        nostr?: {
          getPublicKey(): Promise<string>;
          signEvent(
            event: Record<string, unknown>,
          ): Promise<Record<string, unknown>>;
        };
      }
    ).nostr = {
      async getPublicKey() {
        return extensionPubkey;
      },
      async signEvent(event) {
        return {
          ...event,
          id: "cd".repeat(32),
          pubkey: extensionPubkey,
          sig: "ef".repeat(64),
        };
      },
    };
  }, pubkey);
  await page.route("**/api/join-policy", async (route) => {
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ policy: null }),
    });
  });

  let claimObserved = false;
  await page.route("**/api/invites/claim", async (route) => {
    claimObserved = true;
    const request = route.request();
    const body = request.postData() ?? "";
    expect(JSON.parse(body)).toEqual({
      code: "browser-code",
    });

    const authorization = request.headers().authorization;
    expect(authorization).toMatch(/^Nostr /);
    const event = JSON.parse(
      Buffer.from(authorization.slice("Nostr ".length), "base64").toString(
        "utf8",
      ),
    ) as {
      pubkey: string;
      tags: string[][];
    };
    expect(event.pubkey).toBe(pubkey);
    expect(event.tags).toContainEqual(["u", request.url()]);
    expect(event.tags).toContainEqual(["method", "POST"]);
    expect(event.tags).toContainEqual([
      "payload",
      createHash("sha256").update(body).digest("hex"),
    ]);

    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({
        status: "joined",
        community_id: "community-id",
        host: "127.0.0.1",
        role: "member",
      }),
    });
  });

  await page.goto("/invite/browser-code");
  await page.getByRole("button", { name: "Join in browser" }).click();
  await expect(page).toHaveURL("/");
  expect(claimObserved).toBe(true);
});

for (const [sentinel, guidance] of [
  [
    "invite_restricted",
    "This account, or the account that owns it, is restricted in this community. Contact a community administrator. If the restriction is temporary, try again after it ends.",
  ],
  [
    "invite_owner_mismatch",
    "This account does not match its recorded owner. Use the correct account or owner identity to join this community.",
  ],
]) {
  test(`invite shows recovery for ${sentinel} without automatically retrying`, async ({
    page,
  }) => {
    await page.addInitScript(() => {
      Object.assign(window, {
        nostr: {
          async getPublicKey() {
            return "ab".repeat(32);
          },
          async signEvent(event: Record<string, unknown>) {
            return {
              ...event,
              id: "cd".repeat(32),
              pubkey: "ab".repeat(32),
              sig: "ef".repeat(64),
            };
          },
        },
      });
    });
    await page.route("**/api/join-policy", (route) =>
      route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ policy: null }),
      }),
    );
    let attempts = 0;
    await page.route("**/api/invites/claim", async (route) => {
      attempts++;
      expect(route.request().postDataJSON()).toEqual({ code: "browser-code" });
      await route.fulfill({
        status: 403,
        contentType: "application/json",
        body: JSON.stringify({ error: sentinel }),
      });
    });
    await page.goto("/invite/browser-code");
    const join = page.getByRole("button", { name: "Join in browser" });
    await join.click();
    await expect(page.getByRole("alert")).toHaveText(guidance);
    await expect(join).toBeEnabled();
    expect(attempts).toBe(1);
    await expect(page).toHaveURL(/\/invite\/browser-code$/);
    await join.click();
    await expect(page.getByRole("alert")).toHaveText(guidance);
    expect(attempts).toBe(2);
  });
}

for (const architecture of ["unknown", "x64"]) {
  test(`invite explains Mac support for ${architecture} architecture`, async ({
    browser,
  }) => {
    const context = await browser.newContext({
      userAgent:
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Version/26.5 Safari/605.1.15",
    });
    await context.addInitScript((architecture) => {
      Object.defineProperties(navigator, {
        platform: { configurable: true, value: "MacIntel" },
        maxTouchPoints: { configurable: true, value: 0 },
        userAgentData: {
          configurable: true,
          value:
            architecture === "unknown"
              ? undefined
              : {
                  platform: "macOS",
                  getHighEntropyValues: async () => ({
                    architecture: "x86",
                    bitness: "64",
                  }),
                },
        },
      });
    }, architecture);
    await context.route(
      "https://github.com/block/buzz-app/releases/download/**",
      (route) =>
        route.fulfill({
          contentType: "text/html",
          body: "Installer destination",
        }),
    );
    const page = await context.newPage();
    await page.route("**/api/join-policy", async (route) => {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ policy: null }),
      });
    });
    await page.route("https://api.github.com/**", async (route) => {
      await route.fulfill({
        json: [
          {
            draft: false,
            prerelease: true,
            assets: [
              {
                name: "Buzz_0.4.9_aarch64.dmg",
                browser_download_url:
                  "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_aarch64.dmg",
              },
            ],
          },
        ],
      });
    });

    await page.goto("/invite/demo-code");
    const download = page.getByRole("link", { name: "Download Buzz" });
    await expect(download).toHaveAttribute("aria-haspopup", "dialog");
    await download.click();

    const chooser = page.getByRole("dialog", {
      name: "Which Mac do you have?",
    });
    await expect(chooser).toBeVisible();
    await expect(
      chooser.getByRole("link", { name: /Apple Silicon Mac/ }),
    ).toContainText("Mac with an Apple M-series chip");
    await expect(chooser.getByRole("link", { name: /Older Mac/ })).toHaveCount(
      0,
    );
    await expect(
      chooser.getByText(
        "Buzz for Mac requires Apple Silicon. Intel Macs are not supported.",
      ),
    ).toBeVisible();
    await expect(chooser.getByText("About This Mac")).toBeVisible();

    const openedPagePromise = context.waitForEvent("page");
    await chooser.getByRole("link", { name: /Apple Silicon Mac/ }).click();
    const openedPage = await openedPagePromise;
    await expect(chooser).toBeHidden();
    await expect(openedPage).toHaveURL(
      "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_aarch64.dmg",
    );
    await expect(page).toHaveURL(/\/invite\/demo-code$/);
    await openedPage.close();

    await download.click();
    await expect(chooser).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(chooser).toBeHidden();
    await expect(download).toBeFocused();
    await context.close();
  });
}

test("invite download links to the appropriate platform destination", async ({
  browser,
}) => {
  const devices = [
    {
      name: "iPhone Safari",
      expectedUrl: BUZZ_IOS_APP_STORE_URL,
      platform: "iPhone",
      userAgent:
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15",
      maxTouchPoints: 5,
    },
    {
      name: "iPadOS desktop mode",
      expectedUrl: BUZZ_IOS_APP_STORE_URL,
      platform: "MacIntel",
      userAgent:
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15) AppleWebKit/605.1.15",
      maxTouchPoints: 5,
    },
    {
      name: "Android phone",
      expectedUrl: BUZZ_ANDROID_PLAY_STORE_URL,
      platform: "Linux armv8l",
      userAgent:
        "Mozilla/5.0 (Linux; Android 15; Pixel 9 Pro) AppleWebKit/537.36 Mobile",
      maxTouchPoints: 5,
    },
    {
      name: "Fire tablet",
      expectedUrl: BUZZ_RELEASES_URL,
      platform: "Linux armv8l",
      userAgent:
        "Mozilla/5.0 (Linux; Android 9; KFMAWI) AppleWebKit/537.36 Silk/126.0 like Chrome/126.0.0.0 Safari/537.36",
      maxTouchPoints: 5,
    },
    {
      name: "ChromeOS",
      expectedUrl: BUZZ_RELEASES_URL,
      platform: "Linux x86_64",
      userAgent: "Mozilla/5.0 (X11; CrOS x86_64 16093.68.0) AppleWebKit/537.36",
      maxTouchPoints: 0,
    },
  ];

  for (const device of devices) {
    const context = await browser.newContext({ userAgent: device.userAgent });
    await context.addInitScript(({ platform, maxTouchPoints }) => {
      Object.defineProperties(navigator, {
        platform: { configurable: true, value: platform },
        maxTouchPoints: { configurable: true, value: maxTouchPoints },
        userAgentData: {
          configurable: true,
          value: {
            platform,
            mobile: maxTouchPoints > 0,
            // Store routing must not wait for desktop architecture hints.
            getHighEntropyValues: () => new Promise(() => {}),
          },
        },
      });
    }, device);
    const page = await context.newPage();
    await page.route("**/api/join-policy", async (route) => {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify({ policy: null }),
      });
    });
    await page.route("https://api.github.com/**", async (route) => {
      await route.fulfill({
        status: 200,
        contentType: "application/json",
        headers: { "Access-Control-Allow-Origin": "*" },
        body: JSON.stringify([
          {
            draft: false,
            prerelease: true,
            assets: [
              {
                name: "Buzz_0.4.9_x86_64.AppImage",
                browser_download_url:
                  "https://github.com/block/buzz-app/releases/download/v0.4.9/Buzz_0.4.9_x86_64.AppImage",
              },
            ],
          },
        ]),
      });
    });

    await page.goto("/invite/demo-code");
    await expect(
      page.getByRole("link", { name: "Download Buzz" }),
      device.name,
    ).toHaveAttribute("href", device.expectedUrl);
    await expect(
      page.getByRole("link", { name: "Browse releases" }),
    ).toHaveCount(0);
    await context.route(device.expectedUrl, (route) =>
      route.fulfill({ contentType: "text/html", body: "Store destination" }),
    );
    const destination = context.waitForEvent("page");
    await page.getByRole("link", { name: "Download Buzz" }).click();
    await expect(await destination).toHaveURL(device.expectedUrl);
    await context.close();
  }
});

test("invite shows community artwork and name with a text-only fallback", async ({
  page,
}) => {
  await page.route("**/api/join-policy", (route) =>
    route.fulfill({ json: { policy: null } }),
  );
  await page.route("https://api.github.com/**", (route) =>
    route.fulfill({ json: [] }),
  );
  let metadata: { name: string; icon?: string } = {
    name: "Honeycomb Studios",
    icon:
      "data:image/svg+xml," +
      encodeURIComponent(
        '<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80"><rect width="80" height="80" fill="#D7D72E"/></svg>',
      ),
  };
  await page.route("http://127.0.0.1:4173/", (route) => {
    if (route.request().headers().accept === "application/nostr+json")
      return route.fulfill({ json: metadata });
    return route.continue();
  });
  for (const width of [1280, 375]) {
    await page.setViewportSize({ width, height: 850 });
    await page.goto("/invite/visual-preview");
    await expect(page.locator(".invite-community")).toHaveText(
      "Honeycomb Studios",
    );
    await expect(page.locator(".invite-community-icon")).toBeVisible();
    await expect(
      page.getByRole("link", { name: "Accept invite in Buzz" }),
    ).toHaveAttribute(
      "href",
      "buzz://join?relay=ws%3A%2F%2F127.0.0.1%3A4173&code=visual-preview",
    );
    const widths = await page.evaluate(() => ({
      button: document
        .querySelector(".invite-actions a")
        ?.getBoundingClientRect().width,
      row: document.querySelector(".invite-actions")?.getBoundingClientRect()
        .width,
      overflow: document.documentElement.scrollWidth > innerWidth,
    }));
    expect(widths.button).toBe(widths.row);
    expect(widths.overflow).toBe(false);
  }
  metadata = { name: "Honeycomb Studios", icon: "/missing-community-icon.png" };
  await page.goto("/invite/visual-preview");
  await expect(page.locator(".invite-community")).toHaveText(
    "Honeycomb Studios",
  );
  await expect(page.locator(".invite-community-icon")).toBeHidden();
  metadata = { name: "Buzz Relay" };
  await page.goto("/invite/visual-preview");
  await expect(page.locator(".invite-community")).toHaveText("127.0.0.1:4173");
  await expect(page.locator(".invite-community-icon")).toHaveCount(0);
});

test("invite swarm follows width and height changes with reduced motion", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.route("**/api/join-policy", (route) =>
    route.fulfill({ json: { policy: null } }),
  );
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto("/invite/resize-preview");
  const positions = () =>
    page.locator(".bee-sprite").evaluateAll((sprites) =>
      sprites.map((sprite) => {
        const node = sprite.parentElement;
        const field = node?.parentElement;
        if (!node || !field) throw new Error("Missing bee field");
        const transform = new DOMMatrix(getComputedStyle(node).transform);
        return {
          x: transform.m41 / field.clientWidth,
          y: transform.m42 / field.clientHeight,
        };
      }),
    );
  await expect(page.locator(".bee-sprite")).toHaveCount(24);
  const original = await positions();
  for (const viewport of [
    { width: 700, height: 1000 },
    { width: 700, height: 700 },
    { width: 1800, height: 1200 },
  ]) {
    await page.setViewportSize(viewport);
    await expect
      .poll(async () => {
        const current = await positions();
        return Math.max(
          ...current.map((p, i) =>
            Math.max(
              Math.abs(p.x - original[i].x),
              Math.abs(p.y - original[i].y),
            ),
          ),
        );
      })
      .toBeLessThan(0.001);
    await expect(page.locator(".bee-sprite")).toHaveCount(24);
  }
});

async function trackLaunches(page: Page) {
  const launches: string[] = [];
  const cdp = await page.context().newCDPSession(page);
  cdp.on("Page.frameRequestedNavigation", ({ url }) => {
    if (url.startsWith("buzz:")) launches.push(url);
  });
  await cdp.send("Page.enable");
  return launches;
}

const fixtureDownloadUrl =
  "https://github.com/block/buzz-app/releases/download/v0.0.1/Buzz_0.0.1_x64_unsigned.exe";

async function stubGitHubReleases(page: Page) {
  await page.route("https://api.github.com/**", (route) =>
    route.fulfill({
      headers: { "Access-Control-Allow-Origin": "*" },
      json: [
        {
          draft: false,
          prerelease: false,
          assets: [
            {
              name: "Buzz_0.0.1_x64_unsigned.exe",
              browser_download_url: fixtureDownloadUrl,
            },
          ],
        },
      ],
    }),
  );
}

const openQuery = `?channel=4f1c2a9e-0000-4000-8000-000000000001&id=${"ab".repeat(32)}`;

test("open link hands the buzz:// link to the app", async ({ page }) => {
  const query = openQuery;
  await stubGitHubReleases(page);
  const launches = await trackLaunches(page);

  await page.goto(`/open/message${query}`);

  await expect(
    page.getByRole("heading", { name: "Opening Buzz…" }),
  ).toBeVisible();
  await expect(
    page.getByRole("link", { name: "Open in Buzz" }),
  ).toHaveAttribute("href", `buzz://message${query}`);
  await expect.poll(() => launches).toEqual([`buzz://message${query}`]);
  await expect(
    page.getByRole("link", { name: "Download Buzz" }),
  ).toHaveAttribute("href", fixtureDownloadUrl);
});

const phones = [
  {
    name: "iPhone",
    platform: "iPhone",
    userAgent:
      "Mozilla/5.0 (iPhone; CPU iPhone OS 18_5 like Mac OS X) AppleWebKit/605.1.15",
    userAgentData: undefined,
  },
  {
    name: "iPadOS desktop mode",
    platform: "MacIntel",
    userAgent:
      "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15) AppleWebKit/605.1.15",
    userAgentData: undefined,
  },
  {
    name: "Android",
    platform: "Linux armv8l",
    userAgent:
      "Mozilla/5.0 (Linux; Android 15; Pixel 9 Pro) AppleWebKit/537.36 Mobile",
    userAgentData: { platform: "Android", mobile: true },
  },
];

async function openOnPhone(browser: Browser, phone: (typeof phones)[number]) {
  const context = await browser.newContext({ userAgent: phone.userAgent });
  await context.addInitScript(({ platform, userAgentData }) => {
    Object.defineProperties(navigator, {
      platform: { configurable: true, value: platform },
      maxTouchPoints: { configurable: true, value: 5 },
      userAgentData: { configurable: true, value: userAgentData },
    });
  }, phone);
  const page = await context.newPage();
  await stubGitHubReleases(page);
  return { context, page, launches: await trackLaunches(page) };
}

for (const phone of phones) {
  test(`open link on ${phone.name} waits for a tap`, async ({ browser }) => {
    const { context, page, launches } = await openOnPhone(browser, phone);

    await page.goto(`/open/message${openQuery}`);
    await expect(
      page.getByRole("heading", { name: "Open in Buzz" }),
    ).toBeVisible();
    await expect(
      page.getByText("Tap the button below to open this link in Buzz."),
    ).toBeVisible();
    await expect(
      page.getByRole("link", { name: "Download Buzz" }),
    ).toBeVisible();
    await page.waitForLoadState("networkidle");
    expect(launches).toEqual([]);

    await page.getByRole("link", { name: "Open in Buzz" }).click();
    await expect.poll(() => launches).toEqual([`buzz://message${openQuery}`]);
    await context.close();
  });

  test(`open link on ${phone.name} sends desktop-only links to a computer`, async ({
    browser,
  }) => {
    const { context, page, launches } = await openOnPhone(browser, phone);
    const owner = "cd".repeat(32);
    const event = "ef".repeat(32);

    const channel = "4f1c2a9e-0000-4000-8000-000000000001";

    for (const rest of [
      `channel/${channel}`,
      `message${openQuery}&thread=${event}`,
    ]) {
      await page.goto(`/open/${rest}`);
      await expect(
        page.getByRole("link", { name: "Open in Buzz" }),
        rest,
      ).toHaveAttribute("href", `buzz://${rest}`);
    }
    await page.goto(`/open/message/${openQuery}`);
    await expect(
      page.getByRole("link", { name: "Open in Buzz" }),
    ).toHaveAttribute("href", `buzz://message${openQuery}`);

    for (const rest of [
      "channel/general",
      `channel/${channel}?x=1`,
      `message?channel=${channel}&id=${event}&utm_source=chat`,
      `message?channel=general&id=${event}`,
      `channel/general/${event}`,
      `repo?owner=${owner}&d=demo-repo`,
      `pr?owner=${owner}&d=demo-repo&id=${event}`,
      `issue?owner=${owner}&d=demo-repo&id=${event}`,
      `dm/new?to=${owner}`,
    ]) {
      await page.goto(`/open/${rest}`);
      await expect(
        page.getByRole("heading", { name: "Open this link on a computer" }),
        rest,
      ).toBeVisible();
      await expect(
        page.getByRole("link", { name: "Open in Buzz" }),
      ).toHaveCount(0);
      await expect(
        page.getByRole("link", { name: "Download Buzz" }),
      ).toHaveCount(0);
    }
    await page.waitForLoadState("networkidle");
    expect(launches).toEqual([]);
    await context.close();
  });
}

test("open link forwards every navigation form", async ({ page }) => {
  await stubGitHubReleases(page);
  const owner = "cd".repeat(32);
  const event = "ef".repeat(32);
  for (const rest of [
    "channel/4f1c2a9e-0000-4000-8000-000000000001",
    "channel/general",
    `channel/general/${event}`,
    `message?channel=general&id=${event}&thread=${event}`,
    `message?channel=general&id=${event}&utm_source=chat`,
    `repo?owner=${owner}&d=demo-repo&tab=commits&commit=${"a1".repeat(20)}`,
    `repo?owner=${owner}&d=demo-repo`,
    `pr?owner=${owner}&d=demo-repo&id=${"ef".repeat(32)}`,
    `issue?owner=${owner}&d=demo-repo&id=${"ef".repeat(32)}`,
    `channel/general/${event.toUpperCase()}`,
    `message?channel=general&id=${event.toUpperCase()}&thread=${event.toUpperCase()}`,
    `repo?owner=${owner.toUpperCase()}&d=demo-repo`,
    `pr?owner=${owner.toUpperCase()}&d=demo-repo&id=${event.toUpperCase()}`,
    `issue?owner=${owner.toUpperCase()}&d=demo-repo&id=${event.toUpperCase()}`,
    `dm/new?to=${owner}`,
    `dm/new?to=${owner}&utm_source=chat`,
  ]) {
    await page.goto(`/open/${rest}`);
    await expect(
      page.getByRole("link", { name: "Open in Buzz" }),
    ).toHaveAttribute("href", `buzz://${rest}`);
  }
  // The router drops a trailing slash before the page reads its URL.
  await page.goto(`/open/dm/new/?to=${owner}`);
  await expect(
    page.getByRole("link", { name: "Open in Buzz" }),
  ).toHaveAttribute("href", `buzz://dm/new?to=${owner}`);
});

const malformedHexLinks = (() => {
  const channel = "4f1c2a9e-0000-4000-8000-000000000001";
  const owner = "cd".repeat(32);
  const event = "ef".repeat(32);
  const malformed = ["not-hex", "ef".repeat(31), `${event}0`, "zz".repeat(32)];
  return malformed.flatMap((bad) => [
    `message?channel=${channel}&id=${bad}`,
    `message?channel=general&id=${event}&thread=${bad}`,
    `channel/general/${bad}`,
    `channel/${channel}/${bad}`,
    `repo?owner=${bad}&d=demo-repo`,
    `pr?owner=${bad}&d=demo-repo&id=${event}`,
    `pr?owner=${owner}&d=demo-repo&id=${bad}`,
    `issue?owner=${bad}&d=demo-repo&id=${event}`,
    `issue?owner=${owner}&d=demo-repo&id=${bad}`,
    `dm/new?to=${bad}`,
  ]);
})();

async function expectMalformedHexRefused(page: Page, launches: string[]) {
  for (const rest of malformedHexLinks) {
    await page.goto(`/open/${rest}`);
    await expect(
      page.getByRole("heading", { name: "This link doesn't work" }),
      rest,
    ).toBeVisible();
    await expect(page.getByRole("link", { name: "Open in Buzz" })).toHaveCount(
      0,
    );
  }
  await page.waitForLoadState("networkidle");
  expect(launches).toEqual([]);
}

test("open link refuses ids that are not 64-character hex", async ({
  page,
}) => {
  await stubGitHubReleases(page);
  await expectMalformedHexRefused(page, await trackLaunches(page));
});

for (const phone of phones) {
  test(`open link on ${phone.name} refuses ids that are not 64-character hex`, async ({
    browser,
  }) => {
    const { context, page, launches } = await openOnPhone(browser, phone);
    await expectMalformedHexRefused(page, launches);
    await context.close();
  });
}

test("open link refuses links that are not navigation", async ({ page }) => {
  const launches = await trackLaunches(page);
  const owner = "cd".repeat(32);
  const event = "ef".repeat(32);
  for (const path of [
    "/open/join?relay=wss%3A%2F%2Frelay.example&code=demo-code",
    "/open/connect?relay=wss%3A%2F%2Frelay.example",
    "/open/add-community?relay=wss%3A%2F%2Frelay.example",
    "/open/plugin-install?repository=example-org%2Fplugin",
    "/open/message-extra?channel=general",
    "/open/MESSAGE?channel=general",
    "/open/message%2Fjoin?channel=general",
    "/open//join?code=demo-code",
    "/open/message",
    "/open/message?channel=general",
    `/open/message?id=${event}`,
    `/open/message?channel=&id=${event}`,
    `/open/message?channel=general&channel=random&id=${event}`,
    `/open/message?channel=general&id=${event}&id=${event}`,
    `/open/message?channel=general&id=${event}&thread=${event}&thread=${event}`,
    `/open/message/extra?channel=general&id=${event}`,
    "/open/channel",
    "/open/channel/",
    `/open/channel/general/${event}/extra`,
    "/open/repo",
    `/open/project?owner=${owner}&d=demo-project&tab=board`,
    "/open/project",
    `/open/repo?owner=${owner}`,
    `/open/repo?owner=${owner}&d=demo-repo&tab=code&tab=commits`,
    `/open/pr?owner=${owner}&d=demo-repo`,
    `/open/issue?owner=${owner}&d=demo-repo&id=`,
    `/open/issue/extra?owner=${owner}&d=demo-repo&id=${event}`,
    "/open/dm",
    "/open/dm/new",
    `/open/dm?to=${owner}`,
    `/open/dm/?to=${owner}`,
    `/open/dm/new/extra?to=${owner}`,
    `/open/dm/open?to=${owner}`,
    `/open/DM/new?to=${owner}`,
    `/open/dm/NEW?to=${owner}`,
    "/open/dm/new?to=",
    `/open/dm/new?to=${owner}&to=${owner}`,
    `/open/dm/new?to=${owner.toUpperCase()}`,
  ]) {
    await page.goto(path);
    await expect(
      page.getByRole("heading", { name: "This link doesn't work" }),
      path,
    ).toBeVisible();
    await expect(page.getByRole("link", { name: "Open in Buzz" })).toHaveCount(
      0,
    );
  }
  await page.waitForLoadState("networkidle");
  expect(launches).toEqual([]);
});
