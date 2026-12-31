/**
 * Relay NIP-11 `self` pubkey helpers.
 *
 * Buzz signs authoritative kind:30618 repo-state events with the relay keypair
 * (see crates/buzz-relay/src/api/git/manifest_event.rs). Clients must scope
 * ref-state queries to that pubkey so spoofed 30618 events from other pubkeys
 * are ignored.
 *
 * This module is intentionally alias-free (no `@/` imports, no
 * `import.meta.env`) so `node --test` can import it directly.
 */

const HEX_PUBKEY = /^[0-9a-f]{64}$/;

type Nip11Document = {
  self?: unknown;
};

/** Minimal `fetch` signature accepted by {@link fetchRelaySelfPubkey}. */
export type FetchLike = (
  input: string,
  init?: { headers?: Record<string, string>; signal?: AbortSignal },
) => Promise<{
  ok: boolean;
  status: number;
  json(): Promise<unknown>;
}>;

/** Validate and normalize a hex pubkey (e.g. NIP-11 `self`) to lowercase, or null. */
export function parseRelaySelfPubkey(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const normalized = value.toLowerCase();
  return HEX_PUBKEY.test(normalized) ? normalized : null;
}

/**
 * Trusted authors for a kind:30618 repo-state query.
 *
 * The relay `self` pubkey is required (Buzz signs 30618 with the relay
 * keypair); throws if it is not a valid hex pubkey. The repo owner is included
 * when it is a valid pubkey, for NIP-34 interop with owner-published state.
 */
export function trustedRepoRefAuthors(
  relaySelf: string,
  ownerPubkey?: string | null,
): string[] {
  const relay = parseRelaySelfPubkey(relaySelf);
  if (!relay) {
    throw new Error("Invalid relay `self` pubkey for kind:30618 query");
  }
  const owner = parseRelaySelfPubkey(ownerPubkey);
  return owner && owner !== relay ? [relay, owner] : [relay];
}

/**
 * GET the relay NIP-11 document (`<httpBaseUrl>/info`) and return its `self`
 * pubkey as lowercase hex.
 *
 * Resolves `null` only when the relay answers 2xx but advertises no (or an
 * invalid) `self`. Rejects on network errors, non-2xx responses (the error
 * message includes the HTTP status), and malformed JSON.
 */
export async function fetchRelaySelfPubkey(
  httpBaseUrl: string,
  {
    fetch: fetchImpl,
    signal,
  }: { fetch?: FetchLike; signal?: AbortSignal } = {},
): Promise<string | null> {
  const doFetch: FetchLike = fetchImpl ?? ((input, init) => fetch(input, init));
  // Prefer `/info` (always JSON) — same document as Accept-negotiated `/`.
  const response = await doFetch(`${httpBaseUrl.replace(/\/+$/, "")}/info`, {
    headers: { Accept: "application/nostr+json" },
    signal,
  });
  if (!response.ok) {
    throw new Error(`Relay NIP-11 request failed: HTTP ${response.status}`);
  }
  const doc = (await response.json()) as Nip11Document | null;
  return parseRelaySelfPubkey(doc?.self);
}
