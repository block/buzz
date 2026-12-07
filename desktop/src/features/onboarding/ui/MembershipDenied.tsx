import * as React from "react";
import { Check, Copy, KeyRound, ShieldX, Ticket } from "lucide-react";

import { useCommunityOnboarding } from "@/features/onboarding/communityOnboarding";
import { getIdentity } from "@/shared/api/tauriIdentity";
import type { Identity } from "@/shared/api/types";
import { nsecToNpub } from "@/shared/lib/nostrUtils";
import { canonicalNpub, UNAVAILABLE_KEY_LABEL } from "@/shared/lib/pubkey";
import { Badge } from "@/shared/ui/badge";
import { Button } from "@/shared/ui/button";
import { Input } from "@/shared/ui/input";
import { Spinner } from "@/shared/ui/spinner";
import { StartupWindowDragRegion } from "@/shared/ui/StartupWindowDragRegion";
import { IdentityRecoveryPairing } from "./IdentityRecoveryPairing";
import { InviteRedeemForm } from "./InviteRedeemForm";
import { NostrKeyImportForm } from "./NostrKeyImportForm";
import { writeTextToClipboard } from "@/shared/lib/clipboard";

type MembershipDeniedProps = {
  /** The relay that denied membership — used as the target for bare-code invites. */
  activeRelayUrl: string;
  onBack: () => void;
  onChangeCommunity: () => void;
  onIdentityRecovered?: (identity: Identity) => void;
  onImportKey: (nsec: string, password?: string) => Promise<void>;
  onRetry: () => void;
  pubkey: string;
};

function focusRecoveryHeading(heading: HTMLHeadingElement | null) {
  heading?.focus();
}

export function MembershipDenied({
  activeRelayUrl,
  onBack,
  onChangeCommunity,
  onIdentityRecovered,
  onImportKey,
  onRetry,
  pubkey,
}: MembershipDeniedProps) {
  // Full canonical npub; an unencodable identity renders the neutral label
  // (never raw hex) and is never copyable.
  const identityNpub = React.useMemo(
    () => (pubkey ? canonicalNpub(pubkey) : null),
    [pubkey],
  );
  const npub =
    identityNpub ?? (pubkey ? UNAVAILABLE_KEY_LABEL : "Unknown public key");
  const [copied, setCopied] = React.useState(false);
  const [importError, setImportError] = React.useState<string | null>(null);
  const [recoveryView, setRecoveryView] = React.useState<
    "key" | "backup" | "phone" | null
  >(null);
  const [isImportingKey, setIsImportingKey] = React.useState(false);
  const [nsecInput, setNsecInput] = React.useState("");
  const previewNpub = React.useMemo(() => nsecToNpub(nsecInput), [nsecInput]);
  const trimmedNsec = nsecInput.trim();
  const isValidNsec = previewNpub !== null;

  const [isInviteFormOpen, setIsInviteFormOpen] = React.useState(false);
  const communityOnboarding = useCommunityOnboarding();
  const [phoneRecoveryStatus, setPhoneRecoveryStatus] = React.useState<
    "pairing" | "loading" | "error"
  >("pairing");
  const [phoneRecoveryStep, setPhoneRecoveryStep] = React.useState("loading");
  const showDenialDetails = recoveryView === null || !onIdentityRecovered;

  const loadRecoveredIdentity = React.useCallback(async () => {
    setPhoneRecoveryStatus("loading");
    try {
      onIdentityRecovered?.(await getIdentity());
    } catch {
      setPhoneRecoveryStatus("error");
    }
  }, [onIdentityRecovered]);

  const handleCopy = React.useCallback(async () => {
    if (!identityNpub) return;
    try {
      await writeTextToClipboard(npub);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch {
      // Fallback: select the text so the user can copy manually
    }
  }, [identityNpub, npub]);

  const handleImportKey = React.useCallback(async () => {
    if (!previewNpub) {
      setImportError(
        "That doesn't look like a valid nsec. Paste an nsec1 key.",
      );
      return;
    }

    setImportError(null);
    setIsImportingKey(true);

    try {
      await onImportKey(trimmedNsec);
    } catch (error) {
      setImportError(
        error instanceof Error ? error.message : "Failed to import key.",
      );
    } finally {
      setIsImportingKey(false);
    }
  }, [onImportKey, previewNpub, trimmedNsec]);

  const handleInviteRedeem = React.useCallback(
    (relayWsUrl: string, code: string, policyReceipt?: string) => {
      communityOnboarding.start({
        source: "membership-recovery",
        relayUrl: relayWsUrl,
        inviteCode: code,
        policyReceipt,
      });
    },
    [communityOnboarding],
  );

  return (
    <div
      className="flex h-dvh justify-center overflow-y-auto bg-[radial-gradient(circle_at_top,hsl(var(--primary)/0.14),transparent_48%),linear-gradient(180deg,hsl(var(--background)),hsl(var(--muted)/0.55))] px-4 py-8"
      data-testid="membership-denied"
    >
      <StartupWindowDragRegion />
      <div className="my-auto w-full max-w-md rounded-[28px] border border-border/70 bg-background/92 p-8 shadow-2xl backdrop-blur-sm">
        {showDenialDetails ? (
          <div className="mb-6">
            <div className="space-y-3">
              <Badge variant="warning">Membership required</Badge>
              <div className="flex items-center gap-3">
                <div className="flex h-10 w-10 shrink-0 items-center justify-center rounded-full bg-destructive/10">
                  <ShieldX className="h-4 w-4 text-destructive" />
                </div>
                <h1
                  className="text-2xl font-semibold tracking-tight text-foreground"
                  ref={focusRecoveryHeading}
                  tabIndex={-1}
                >
                  Not a member yet
                </h1>
              </div>
              <p className="text-sm leading-6 text-muted-foreground">
                This relay requires an invitation. Ask a relay admin to add you
                as a member, then come back and try again.
              </p>
            </div>

            <div className="mt-6 space-y-3">
              <div className="space-y-1.5">
                <p className="text-xs font-medium text-muted-foreground">
                  Your public key (npub)
                </p>
                <div className="flex items-center gap-2">
                  <code className="min-w-0 flex-1 truncate rounded-xl border border-border/70 bg-muted/30 px-3 py-2.5 font-mono text-xs text-foreground">
                    {npub}
                  </code>
                  <Button
                    className="shrink-0"
                    disabled={!identityNpub}
                    onClick={() => {
                      void handleCopy();
                    }}
                    size="icon"
                    title="Copy npub"
                    type="button"
                    variant="outline"
                  >
                    {copied ? (
                      <Check className="h-4 w-4 text-emerald-500" />
                    ) : (
                      <Copy className="h-4 w-4" />
                    )}
                  </Button>
                </div>
              </div>
              <p className="text-xs leading-5 text-muted-foreground">
                This is your public identity — it&apos;s safe to share. Send it
                to the relay admin so they can invite you.
              </p>
            </div>
          </div>
        ) : null}

        <div className="flex flex-col gap-2">
          {isInviteFormOpen ? (
            <InviteRedeemForm
              defaultRelayUrl={activeRelayUrl}
              error={null}
              isRedeeming={false}
              onCancel={() => setIsInviteFormOpen(false)}
              onRedeem={handleInviteRedeem}
            />
          ) : recoveryView === "phone" ? (
            <section className="space-y-4">
              <h1
                className="text-2xl font-semibold tracking-tight"
                ref={focusRecoveryHeading}
                tabIndex={-1}
              >
                Recover from your phone
              </h1>
              {phoneRecoveryStatus === "pairing" ? (
                <>
                  <p className="text-sm text-muted-foreground">
                    {phoneRecoveryStep === "loading" ||
                    phoneRecoveryStep === "qr"
                      ? "Scan this code with a device where you’re currently signed in to Buzz."
                      : "Confirm the code before sharing your identity."}
                  </p>
                  <div className="grid justify-items-center">
                    <IdentityRecoveryPairing
                      onRecovered={loadRecoveredIdentity}
                      onStepChange={setPhoneRecoveryStep}
                    />
                  </div>
                  <Button
                    className="w-full"
                    disabled={
                      phoneRecoveryStep === "receiving" ||
                      phoneRecoveryStep === "done"
                    }
                    onClick={() => setRecoveryView("key")}
                    type="button"
                    variant="ghost"
                  >
                    Back
                  </Button>
                </>
              ) : phoneRecoveryStatus === "error" ? (
                <>
                  <p className="text-sm text-destructive" role="alert">
                    Your identity was received, but Buzz couldn’t load it.
                  </p>
                  <Button
                    onClick={() => void loadRecoveredIdentity()}
                    type="button"
                  >
                    Try again
                  </Button>
                </>
              ) : (
                <p className="text-sm text-muted-foreground" role="status">
                  Loading your recovered identity…
                </p>
              )}
            </section>
          ) : recoveryView === "backup" ? (
            <section className="space-y-4">
              <h1
                className="text-2xl font-semibold tracking-tight"
                ref={focusRecoveryHeading}
                tabIndex={-1}
              >
                Restore from a backup file
              </h1>
              <NostrKeyImportForm
                footerMode="inline"
                mode="backup"
                onBack={() => setRecoveryView("key")}
                onImport={onImportKey}
              />
            </section>
          ) : recoveryView === "key" ? (
            <form
              className="flex flex-col gap-3"
              onSubmit={(event) => {
                event.preventDefault();
                void handleImportKey();
              }}
            >
              {onIdentityRecovered ? (
                <>
                  <h1
                    className="text-2xl font-semibold tracking-tight"
                    ref={focusRecoveryHeading}
                    tabIndex={-1}
                  >
                    Recover an existing identity
                  </h1>
                  <div className="flex flex-wrap gap-2">
                    <Button
                      disabled={isImportingKey}
                      onClick={() => {
                        setPhoneRecoveryStep("loading");
                        setRecoveryView("phone");
                      }}
                      size="sm"
                      type="button"
                      variant="outline"
                    >
                      Recover from your phone
                    </Button>
                    <Button
                      disabled={isImportingKey}
                      onClick={() => setRecoveryView("backup")}
                      size="sm"
                      type="button"
                      variant="outline"
                    >
                      Use a backup file
                    </Button>
                  </div>
                </>
              ) : null}
              <div className="space-y-1.5 text-left">
                <label
                  className="text-sm font-medium text-foreground"
                  htmlFor="membership-denied-nsec"
                >
                  Private key
                </label>
                <Input
                  autoComplete="off"
                  autoCorrect="off"
                  data-testid="membership-denied-nsec-input"
                  disabled={isImportingKey}
                  id="membership-denied-nsec"
                  onChange={(event) => {
                    setNsecInput(event.target.value);
                    setImportError(null);
                  }}
                  placeholder="nsec1..."
                  spellCheck={false}
                  type="password"
                  value={nsecInput}
                />
              </div>

              {previewNpub ? (
                <div
                  className="flex items-start gap-2 rounded-md border border-primary/30 bg-primary/5 px-3 py-2 text-xs"
                  data-testid="membership-denied-npub-preview"
                >
                  <Check className="mt-0.5 h-4 w-4 shrink-0 text-primary" />
                  <div className="min-w-0 space-y-0.5">
                    <p className="font-medium text-foreground">
                      This will use this Nostr identity:
                    </p>
                    <p className="break-all font-mono text-2xs text-muted-foreground">
                      {previewNpub}
                    </p>
                  </div>
                </div>
              ) : null}

              {importError ? (
                <p className="text-center text-sm text-destructive">
                  {importError}
                </p>
              ) : null}

              <Button
                className="w-full"
                data-testid="membership-denied-import-key"
                disabled={!isValidNsec || isImportingKey}
                type="submit"
              >
                {isImportingKey ? (
                  <Spinner
                    aria-label="Importing key"
                    className="h-4 w-4 border-2"
                  />
                ) : (
                  "Import key"
                )}
              </Button>
              <Button
                className="w-full text-muted-foreground hover:text-accent-foreground"
                disabled={isImportingKey}
                onClick={() => {
                  setImportError(null);
                  setRecoveryView(null);
                  setNsecInput("");
                }}
                type="button"
                variant="ghost"
              >
                Back
              </Button>
            </form>
          ) : (
            <>
              <Button className="w-full" onClick={onRetry} type="button">
                Try again
              </Button>
              <div className="flex gap-2">
                <Button
                  className="flex-1 text-muted-foreground hover:text-accent-foreground"
                  onClick={onBack}
                  type="button"
                  variant="ghost"
                >
                  Back
                </Button>
                <Button
                  className="flex-1 text-muted-foreground hover:text-accent-foreground"
                  onClick={onChangeCommunity}
                  type="button"
                  variant="ghost"
                >
                  Change community
                </Button>
              </div>
              <button
                className="flex w-full items-center justify-center gap-1.5 text-xs text-muted-foreground transition-colors hover:text-foreground"
                data-testid="membership-denied-redeem-invite"
                onClick={() => setIsInviteFormOpen(true)}
                type="button"
              >
                <Ticket className="h-4 w-4" />
                Have an invite?
              </button>
              <button
                className="flex w-full items-center justify-center gap-1.5 text-xs text-muted-foreground transition-colors hover:text-foreground"
                data-testid="membership-denied-change-key"
                onClick={() => {
                  setImportError(null);
                  setRecoveryView("key");
                }}
                type="button"
              >
                <KeyRound className="h-4 w-4" />
                {onIdentityRecovered
                  ? "Recover an existing identity"
                  : "Use a different key"}
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
