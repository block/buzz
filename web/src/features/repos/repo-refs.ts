/**
 * kind:30618 repo-state resolution (NIP-34).
 *
 * Alias-free (relative `.ts` imports only, no `import.meta.env`) so
 * `node --test` can import it; `use-repo-refs.ts` injects the relay I/O.
 */
import {
  parseRelaySelfPubkey,
  trustedRepoRefAuthors,
} from "../../shared/lib/relay-self.ts";

export const REPO_STATE_KIND = 30618;

export interface RepoRefs {
  branches: string[];
  tags: string[];
  head: { ref: string; sha: string } | null;
}

/** The subset of a Nostr event that ref-state resolution reads. */
export interface RepoStateEvent {
  id: string;
  pubkey: string;
  kind: number;
  created_at: number;
  tags: string[][];
}

// A type alias (not an interface) so it stays assignable to NostrFilter's
// `#${string}` index signature.
export type RepoStateFilter = {
  kinds: number[];
  authors: string[];
  "#d": string[];
};

export interface FetchRepoRefsDeps {
  /** Resolve the relay NIP-11 `self` pubkey (null when not advertised). */
  getRelaySelf: (signal?: AbortSignal) => Promise<string | null>;
  /** Run a NIP-01 REQ against the relay and collect events until EOSE. */
  queryEvents: (filter: RepoStateFilter) => Promise<RepoStateEvent[]>;
  signal?: AbortSignal;
}

/** NIP-01 replaceable ordering: newer `created_at` wins, then lower `id`. */
function isNewer(a: RepoStateEvent, b: RepoStateEvent): boolean {
  if (a.created_at !== b.created_at) return a.created_at > b.created_at;
  return a.id < b.id;
}

/**
 * Pick the single authoritative kind:30618 event for `repoId`.
 *
 * Only events of kind 30618 with a matching `d` tag and signed by a trusted
 * author count. The newest relay-`self`-signed event wins; the newest
 * owner-signed event is used only when the relay has published none. Refs are
 * never merged across authors or events.
 */
export function selectAuthoritativeRepoState(
  events: RepoStateEvent[],
  repoId: string,
  relaySelf: string,
  ownerPubkey?: string | null,
): RepoStateEvent | null {
  const relay = parseRelaySelfPubkey(relaySelf);
  if (!relay) {
    throw new Error("Invalid relay `self` pubkey for kind:30618 selection");
  }
  const owner = parseRelaySelfPubkey(ownerPubkey);

  let newestRelay: RepoStateEvent | null = null;
  let newestOwner: RepoStateEvent | null = null;
  for (const event of events) {
    if (event.kind !== REPO_STATE_KIND) continue;
    const d = event.tags.find((tag) => tag[0] === "d")?.[1];
    if (d !== repoId) continue;
    const author = parseRelaySelfPubkey(event.pubkey);
    if (author === relay) {
      if (!newestRelay || isNewer(event, newestRelay)) newestRelay = event;
    } else if (owner && author === owner) {
      if (!newestOwner || isNewer(event, newestOwner)) newestOwner = event;
    }
  }
  return newestRelay ?? newestOwner;
}

/** Extract branches, tags, and HEAD from one kind:30618 event. */
export function parseRepoState(event: RepoStateEvent): RepoRefs {
  const branches: string[] = [];
  const tags: string[] = [];
  const branchShas = new Map<string, string>();
  let headRef: string | null = null;

  for (const [name, value] of event.tags) {
    if (!name || !value) continue;
    if (name === "HEAD" && value.startsWith("ref: refs/heads/")) {
      headRef = value.slice("ref: refs/heads/".length);
    } else if (name.startsWith("refs/heads/")) {
      const branch = name.slice("refs/heads/".length);
      branches.push(branch);
      if (!branchShas.has(branch)) branchShas.set(branch, value);
    } else if (name.startsWith("refs/tags/")) {
      tags.push(name.slice("refs/tags/".length));
    }
  }

  const head =
    headRef === null
      ? null
      : { ref: headRef, sha: branchShas.get(headRef) ?? "" };
  return { branches, tags, head };
}

/**
 * Fetch refs for `repoId`, scoped to the relay `self` pubkey (plus the repo
 * owner when known). Fails closed: throws instead of issuing an unscoped
 * query when the relay does not advertise a valid `self`.
 */
export async function fetchRepoRefs(
  repoId: string,
  ownerPubkey: string | null | undefined,
  { getRelaySelf, queryEvents, signal }: FetchRepoRefsDeps,
): Promise<RepoRefs> {
  const relayPubkey = parseRelaySelfPubkey(await getRelaySelf(signal));
  if (!relayPubkey) {
    throw new Error(
      "Relay NIP-11 `self` pubkey unavailable; refusing unscoped kind:30618 query",
    );
  }
  signal?.throwIfAborted();
  const events = await queryEvents({
    kinds: [REPO_STATE_KIND],
    authors: trustedRepoRefAuthors(relayPubkey, ownerPubkey),
    "#d": [repoId],
  });
  const event = selectAuthoritativeRepoState(
    events,
    repoId,
    relayPubkey,
    ownerPubkey,
  );
  return event ? parseRepoState(event) : { branches: [], tags: [], head: null };
}
