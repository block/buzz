import { hexToBytes } from "@noble/hashes/utils.js";
import { expect, test } from "@playwright/test";
import { nsecEncode } from "nostr-tools/nip19";

import { waitForAnimations } from "../helpers/animations";
import { installMockBridge, TEST_IDENTITIES } from "../helpers/bridge";
import { passThroughBackupStep } from "../helpers/onboarding";

test("normal first launch uses the already-persisted identity", async ({
  page,
}) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await installMockBridge(page, undefined, {
    skipCommunitySeed: true,
    skipOnboardingSeed: true,
  });
  await page.goto("/");

  const gate = page.getByTestId("machine-onboarding-gate");
  await expect(gate).toBeVisible();
  await expect(gate).toHaveCSS("background-color", "rgb(215, 215, 46)");
  // Landing carries a subtle dot-grid pattern over the chartreuse fill.
  await expect(gate).toHaveCSS("background-image", /radial-gradient/);
  await expect(gate).toHaveCSS("color", "rgb(23, 23, 23)");
  await expect(
    page.getByRole("button", { name: "Create a new identity key" }),
  ).toHaveCSS("background-color", "rgb(23, 23, 23)");
  await page.getByRole("button", { name: "Create a new identity key" }).click();
  await page.getByRole("button", { name: "Create my private key" }).click();

  await expect(
    page.getByRole("heading", {
      name: "Your private identity key",
    }),
  ).toBeVisible();
  // Non-landing pages layer the dot grid over the chartreuse→light-blue gradient.
  await expect(gate).toHaveCSS(
    "background-image",
    /radial-gradient\(.*\), linear-gradient\(.*rgb\(215, 215, 46\).*rgb\(215, 231, 246\)\)/s,
  );
  await expect(gate).toHaveCSS("color", "rgb(23, 23, 23)");
  const commands = await page.evaluate(
    () =>
      (
        window as Window & {
          __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{ command: string }>;
        }
      ).__BUZZ_E2E_COMMAND_PAYLOADS__ ?? [],
  );
  expect(commands.some((entry) => entry.command === "get_identity")).toBe(true);
  expect(
    commands.some((entry) => entry.command === "persist_current_identity"),
  ).toBe(false);
});

test("lost boot opens onboarding gate directly on the key-import page", async ({
  page,
}, testInfo) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await expect(page.getByTestId("machine-onboarding-gate")).toBeVisible();
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toBeVisible();
  await page.waitForTimeout(1_000);
  await page.screenshot({
    path: testInfo.outputPath("desktop-private-key-recovery.png"),
  });
});

test("lost boot keeps the pairing-code action stable while generating", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true, pairingStartDelayMs: 2_500 },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await page.getByTestId("nostr-import-phone-link").click();
  const copyButton = page.getByTestId("copy-identity-recovery-code");
  await expect(copyButton).toBeVisible();
  await expect(copyButton).toBeDisabled();
  await expect(copyButton).toHaveText("Generating pairing code...");
  const loadingButton = await copyButton.elementHandle();

  await expect(copyButton).toBeEnabled();
  await expect(copyButton).toHaveText("Copy pairing code");
  expect(
    await copyButton.evaluate(
      (button, loading) => button === loading,
      loadingButton,
    ),
  ).toBe(true);
});

test("lost boot offers phone recovery with a single-use QR", async ({
  page,
}, testInfo) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await page.getByTestId("nostr-import-phone-link").click();
  await expect(page.getByTestId("identity-recovery-pairing")).toBeVisible();
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();
  await expect(
    page.getByText(
      "Scan this code with a device where you’re currently signed in to Buzz.",
    ),
  ).toBeVisible();
  await expect(
    page.getByText("On your phone, open Settings → Send identity to desktop."),
  ).toHaveCount(0);
  await waitForAnimations(page);
  await page.screenshot({
    path: testInfo.outputPath("desktop-phone-recovery-qr.png"),
    fullPage: true,
  });

  const copyButton = page.getByTestId("copy-identity-recovery-code");
  await expect(copyButton).toHaveText("Copy pairing code");
  await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
  await copyButton.click();
  await expect(copyButton).toHaveText("Copied");

  const copiedPayload = await page.evaluate(() => {
    const log = (
      window as Window & {
        __BUZZ_E2E_COMMAND_LOG__?: Array<{
          command: string;
          payload: Record<string, unknown> | null;
        }>;
      }
    ).__BUZZ_E2E_COMMAND_LOG__;
    return log?.findLast(({ command }) => command === "copy_text_to_clipboard")
      ?.payload;
  });
  expect(copiedPayload?.text).toMatch(/^nostrpair:\/\/.+&mode=recover$/);

  const commands = await page.evaluate(
    () =>
      (
        window as Window & {
          __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{ command: string }>;
        }
      ).__BUZZ_E2E_COMMAND_PAYLOADS__ ?? [],
  );
  expect(
    commands.some(
      (entry) => entry.command === "start_identity_recovery_pairing",
    ),
  ).toBe(true);
});

test("phone recovery uses the desktop pairing card semantics", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await page.getByTestId("nostr-import-phone-link").click();
  const card = page.getByTestId("identity-recovery-pairing");
  const stage = page.getByTestId("identity-recovery-stage");
  const qrContainer = card.getByTestId("identity-recovery-qr-container");
  const qrCode = card.getByTestId("identity-recovery-qr");
  const copyButton = card.getByTestId("copy-identity-recovery-code");
  await expect(qrCode).toBeVisible();
  await expect(card).toHaveCSS("border-top-width", "0px");
  await expect(qrContainer).toHaveCSS("border-top-width", "0px");
  await expect(card).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
  await expect(qrContainer).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
  await expect(qrCode).toHaveAttribute("data-qr-matrix-size", "57");
  await expect(qrCode.locator("[data-qr-finder-pattern]")).toHaveCount(3);
  await expect(qrCode.locator(".buzz-qr-cell-reveal").first()).toHaveCSS(
    "animation-name",
    "buzz-qr-cell-reveal",
  );
  await waitForAnimations(page);
  const [stageBox, cardBox, qrBox, copyBox] = await Promise.all([
    stage.boundingBox(),
    card.boundingBox(),
    qrContainer.boundingBox(),
    copyButton.boundingBox(),
  ]);
  expect(stageBox).not.toBeNull();
  expect(cardBox).not.toBeNull();
  expect(qrBox).not.toBeNull();
  expect(copyBox).not.toBeNull();
  expect(
    Math.abs(
      (cardBox?.y ?? 0) +
        (cardBox?.height ?? 0) / 2 -
        ((stageBox?.y ?? 0) + (stageBox?.height ?? 0) / 2),
    ),
  ).toBeLessThan(1);
  expect(Math.abs((copyBox?.x ?? 0) - (qrBox?.x ?? 0))).toBeLessThan(1);
  expect(Math.abs((copyBox?.width ?? 0) - (qrBox?.width ?? 0))).toBeLessThan(1);

  await page.evaluate(async () => {
    await window.__TAURI_INTERNALS__?.invoke?.("plugin:event|emit", {
      event: "pairing-sas-received",
      payload: { sas: "123456" },
    });
  });

  await expect(
    card.getByText("Does this code match your phone?"),
  ).toBeVisible();
  await expect(
    page.getByText("Confirm the code before sharing your identity."),
  ).toBeVisible();
  await expect(
    card.getByText(
      "This gives this desktop permanent access to your Buzz identity. Only continue if you trust it.",
    ),
  ).toBeVisible();
  await expect(card.getByText(/On your phone, open Settings/)).toHaveCount(0);
  await expect(card.getByTestId("identity-recovery-sas")).toHaveText("123 456");
  await expect(card.getByTestId("confirm-identity-recovery-sas")).toHaveText(
    "Codes match",
  );
  await expect(card.getByTestId("deny-identity-recovery-sas")).toHaveText(
    "Cancel",
  );
  const cancelBox = await card
    .getByTestId("deny-identity-recovery-sas")
    .boundingBox();
  const confirmBox = await card
    .getByTestId("confirm-identity-recovery-sas")
    .boundingBox();
  expect(cancelBox).not.toBeNull();
  expect(confirmBox).not.toBeNull();
  expect((cancelBox?.y ?? 0) - (confirmBox?.y ?? 0)).toBeGreaterThan(
    confirmBox?.height ?? 0,
  );
});

test("canceling recovery uses the standard pairing cancellation state", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await page.getByTestId("nostr-import-phone-link").click();
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();

  await page.evaluate(async () => {
    await window.__TAURI_INTERNALS__?.invoke?.("plugin:event|emit", {
      event: "pairing-sas-received",
      payload: { sas: "123456" },
    });
  });
  await page.getByTestId("deny-identity-recovery-sas").click();

  await expect(
    page.getByText("The codes didn't match. Pairing was canceled."),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Try again" })).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window.__BUZZ_E2E_COMMAND_LOG__ ?? []).filter(
            ({ command }) => command === "cancel_pairing",
          ).length,
      ),
    )
    .toBeGreaterThan(0);
});

test("phone recovery continues to harness setup without creating or restarting", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await page.getByTestId("nostr-import-phone-link").click();
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();

  await page.evaluate(async () => {
    await window.__TAURI_INTERNALS__?.invoke?.(
      "complete_identity_recovery_pairing",
    );
  });

  await expect(
    page.getByRole("heading", { name: "Connect your AI provider" }),
  ).toBeVisible();
  await expect(page.getByTestId("relaunch-required")).toHaveCount(0);
  await expect(
    page.getByRole("heading", {
      name: "Your private identity key",
    }),
  ).toHaveCount(0);
});

test("recovery turns relay failures into actionable copy", async ({ page }) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await page.getByTestId("nostr-import-phone-link").click();
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();

  await page.evaluate(async () => {
    await window.__TAURI_INTERNALS__?.invoke?.("plugin:event|emit", {
      event: "pairing-error",
      payload: { message: "failed to send sas-confirm" },
    });
  });

  await expect(
    page.getByText(
      "This pairing code expired or lost its connection. Create a new code and try again.",
    ),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Try again" })).toBeVisible();
});

test("desktop refreshes recovery codes before the relay expires them", async ({
  page,
}) => {
  await page.clock.install();
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await page.getByTestId("nostr-import-phone-link").click();
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();

  const recoveryStarts = () =>
    page.evaluate(
      () =>
        (window.__BUZZ_E2E_COMMAND_LOG__ ?? []).filter(
          ({ command }) => command === "start_identity_recovery_pairing",
        ).length,
    );
  await expect.poll(recoveryStarts).toBe(1);

  await page.clock.fastForward(90_000);
  await expect.poll(recoveryStarts).toBe(2);
  await expect(page.getByTestId("identity-recovery-qr")).toBeVisible();
});

test("importing a key from lost mode shows the relaunch-required screen", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toBeVisible();

  const importedNsec = nsecEncode(hexToBytes(TEST_IDENTITIES.alice.privateKey));
  await page.getByTestId("nostr-import-nsec-input").fill(importedNsec);
  await expect(page.getByTestId("nostr-import-npub-preview")).toBeVisible();
  await page.getByTestId("nostr-import-submit").click();

  await expect(page.getByTestId("relaunch-required")).toBeVisible();
});

test("start-new-identity from lost mode persists the ephemeral key after confirmation", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toBeVisible();

  page.on("dialog", (dialog) => dialog.accept());
  await page.getByRole("button", { name: "Start new identity" }).click();

  await expect(page.getByTestId("relaunch-required")).toBeVisible();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as Window & {
              __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{ command: string }>;
            }
          ).__BUZZ_E2E_COMMAND_PAYLOADS__?.some(
            (e) => e.command === "persist_current_identity",
          ) ?? false,
      ),
    )
    .toBe(true);
});

for (const communityAlreadyConfigured of [true, false]) {
  test(`starting a new identity still allows phone recovery after ${communityAlreadyConfigured ? "existing" : "first"} community membership denial`, async ({
    page,
  }, testInfo) => {
    const relayUrl = "wss://community.example.org";
    if (communityAlreadyConfigured) {
      await page.addInitScript(
        ({ originalPubkey, relayUrl }) => {
          const communityId = "e2e-existing-community";
          window.localStorage.setItem("buzz-active-community-id", communityId);
          window.localStorage.setItem(
            "buzz-communities",
            JSON.stringify([
              {
                id: communityId,
                name: "Example Community",
                relayUrl,
                pubkey: originalPubkey,
                addedAt: new Date().toISOString(),
              },
              {
                id: "e2e-second-community",
                name: "Second Community",
                relayUrl: "wss://second.example.org",
                pubkey: originalPubkey,
                addedAt: new Date().toISOString(),
              },
            ]),
          );
        },
        { originalPubkey: TEST_IDENTITIES.alice.pubkey, relayUrl },
      );
    }
    const bridgeOptions = {
      relayWsUrl: relayUrl,
      skipCommunitySeed: true,
      skipOnboardingSeed: true,
    };
    await installMockBridge(page, { identityLost: true }, bridgeOptions);
    await page.goto("/");
    page.once("dialog", (dialog) => dialog.accept());
    await page.getByRole("button", { name: "Start new identity" }).click();
    await expect(page.getByTestId("relaunch-required")).toBeVisible();
    await page.getByTestId("relaunch-app").click();
    await expect
      .poll(() =>
        page.evaluate(() =>
          window.__BUZZ_E2E_COMMAND_LOG__?.map(({ command }) => command),
        ),
      )
      .toContain("plugin:process|restart");

    // The native restart is a no-op in the bridge. Open a new page in the
    // same context so app storage survives and the replacement key starts loaded.
    const relaunched = await page.context().newPage();
    await installMockBridge(
      relaunched,
      {
        profileHasEvent: false,
        profileUpdateError: "relay error 403: relay_membership_required",
        relayRequiresMembership: false,
        searchProfiles: [
          { pubkey: TEST_IDENTITIES.alice.pubkey, displayName: "Alice" },
        ],
      },
      bridgeOptions,
    );
    await relaunched.goto("/");

    await relaunched
      .getByRole("button", { name: "Create a new identity key" })
      .click();
    await relaunched
      .getByRole("button", { name: "Create my private key" })
      .click();
    await passThroughBackupStep(relaunched);
    await relaunched.getByTestId("onboarding-setup-skip").click();
    if (communityAlreadyConfigured) {
      await expect(
        relaunched.getByRole("heading", { name: "What should we call you?" }),
      ).toBeVisible();
      await waitForAnimations(relaunched);
      await relaunched
        .getByTestId("onboarding-display-name")
        .fill("Example User");
      await relaunched.getByTestId("onboarding-next").click();
    } else {
      await relaunched.getByTestId("community-choice-join").click();
      await relaunched.getByTestId("invite-redeem-input").fill(relayUrl);
      await relaunched.getByTestId("invite-redeem-submit").click();
      await relaunched
        .getByTestId("community-profile-name-key")
        .fill("Example User");
      await relaunched.getByTestId("community-profile-next").click();
    }

    const denial = relaunched.getByTestId("membership-denied");
    await expect(
      denial.getByRole("heading", { name: "Not a member yet" }),
    ).toBeVisible();
    await waitForAnimations(relaunched);
    await relaunched.screenshot({
      path: testInfo.outputPath("membership-denial.png"),
    });
    const recover = denial.getByRole("button", {
      name: "Recover an existing identity",
    });
    await expect(recover).toBeVisible();
    await recover.click();
    await expect(
      denial.getByLabel("Private key", { exact: true }),
    ).toBeVisible();
    await denial.getByRole("button", { name: "Use a backup file" }).click();
    await expect(
      denial.getByTestId("nostr-import-backup-picker"),
    ).toBeVisible();
    await denial.getByRole("button", { name: "Back", exact: true }).click();

    const recoverFromPhone = denial.getByRole("button", {
      name: "Recover from your phone",
    });
    const qr = denial.getByTestId("identity-recovery-qr");
    await relaunched.setViewportSize({ width: 900, height: 650 });
    await recoverFromPhone.click();
    await expect(qr).toBeVisible();
    await waitForAnimations(relaunched);
    await relaunched.screenshot({
      path: testInfo.outputPath("phone-recovery.png"),
    });
    const back = denial.getByRole("button", { name: "Back", exact: true });
    await expect(back).toBeInViewport({ ratio: 1 });
    await back.click();
    await expect(recoverFromPhone).toBeVisible();
    await expect(qr).toHaveCount(0);

    await recoverFromPhone.click();
    await expect(qr).toBeVisible();
    const originalIdentity = TEST_IDENTITIES.alice;
    const machineCompletionKey = `buzz-machine-onboarding-complete.v2:${originalIdentity.pubkey}`;
    expect(
      await relaunched.evaluate(
        (key) => localStorage.getItem(key),
        machineCompletionKey,
      ),
    ).toBeNull();
    await relaunched.evaluate(async () => {
      await window.__TAURI_INTERNALS__?.invoke?.("plugin:event|emit", {
        event: "pairing-sas-received",
        payload: { sas: "123456" },
      });
    });
    const confirmCode = denial.getByRole("button", { name: "Codes match" });
    await expect(confirmCode).toBeInViewport({ ratio: 1 });
    await confirmCode.click();
    await expect(
      denial.getByRole("button", { name: "Back", exact: true }),
    ).toBeDisabled();
    if (communityAlreadyConfigured) {
      await relaunched.evaluate(() => {
        // Let the recovered key's seeded relay profile be visible on lookup.
        const mock = window.__BUZZ_E2E__?.mock;
        if (mock) mock.profileHasEvent = undefined;
      });
    }
    await relaunched.evaluate(async (identity) => {
      await window.__TAURI_INTERNALS__?.invoke?.(
        "complete_identity_recovery_pairing",
        { identity },
      );
    }, originalIdentity);

    await expect(denial).toHaveCount(0);
    if (communityAlreadyConfigured) {
      const newRelayUrl = "wss://third.example.org";
      await relaunched.getByTestId("community-rail-add").click();
      await relaunched.getByTestId("add-community-join").click();
      await relaunched.getByTestId("invite-redeem-input").fill(newRelayUrl);
      await relaunched.getByTestId("invite-redeem-submit").click();
      await expect
        .poll(() =>
          relaunched.evaluate((url) => {
            const communities = JSON.parse(
              localStorage.getItem("buzz-communities") ?? "[]",
            ) as Array<{ relayUrl: string; pubkey?: string }>;
            return communities.find(({ relayUrl }) => relayUrl === url)?.pubkey;
          }, newRelayUrl),
        )
        .toBe(originalIdentity.pubkey);
    } else {
      const recoveredName = relaunched.getByTestId(
        "community-profile-name-key",
      );
      await expect(recoveredName).toBeVisible();
      await expect(recoveredName).not.toHaveValue("Example User");
    }
    expect(
      await relaunched.evaluate(
        (key) => localStorage.getItem(key),
        machineCompletionKey,
      ),
    ).toBe("true");
  });
}

test("cancelling start-new-identity in lost mode stays on the import screen", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLost: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toBeVisible();

  page.on("dialog", (dialog) => dialog.dismiss());
  await page.getByRole("button", { name: "Start new identity" }).click();

  // Still on the import screen — no navigation, no persist
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toBeVisible();
  await expect(page.getByTestId("relaunch-required")).toHaveCount(0);
});

test("locked boot shows the keyring-locked screen without the onboarding gate or key-import UI", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLocked: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await expect(page.getByTestId("keyring-locked")).toBeVisible();
  await expect(page.getByTestId("onboarding-gate")).toHaveCount(0);
  await expect(
    page.getByRole("heading", { name: "Enter your private key" }),
  ).toHaveCount(0);
});

test("locked boot can re-import a key and requires relaunch", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLocked: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await expect(page.getByTestId("keyring-locked")).toBeVisible();
  page.on("dialog", (dialog) => dialog.accept());
  await page
    .getByRole("button", { name: "Re-import your key instead" })
    .click();

  const importedNsec = nsecEncode(hexToBytes(TEST_IDENTITIES.alice.privateKey));
  await page.getByTestId("nostr-import-nsec-input").fill(importedNsec);
  await expect(page.getByTestId("nostr-import-npub-preview")).toBeVisible();
  await page.getByTestId("nostr-import-submit").click();

  await expect(page.getByTestId("relaunch-required")).toBeVisible();
  await expect(page.getByTestId("keyring-locked")).toHaveCount(0);
});

test("locked screen relaunch button records the process-restart invoke", async ({
  page,
}) => {
  await installMockBridge(
    page,
    { identityLocked: true },
    { skipOnboardingSeed: true },
  );
  await page.goto("/");

  await expect(page.getByTestId("keyring-locked")).toBeVisible();
  await page.getByTestId("relaunch-app").click();

  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (
            window as Window & {
              __BUZZ_E2E_COMMAND_PAYLOADS__?: Array<{ command: string }>;
            }
          ).__BUZZ_E2E_COMMAND_PAYLOADS__?.some(
            (e) => e.command === "plugin:process|restart",
          ) ?? false,
      ),
    )
    .toBe(true);
});
