import { useQuery, useQueryClient } from "@tanstack/react-query";
import { queryEvents } from "@/shared/lib/nostr-client";
import { fetchRelaySelfPubkey } from "@/shared/lib/relay-self";
import { relayHttpBaseUrl, relayWsUrl } from "@/shared/lib/relay-url";
import { fetchRepoRefs, type RepoRefs } from "./repo-refs";

export type { RepoRefs } from "./repo-refs";

/**
 * The relay `self` key rarely changes; share one `/info` lookup across all
 * repo refs queries. Failures are not cached (fetchQuery keeps no data).
 */
const RELAY_SELF_STALE_MS = 5 * 60_000;

export function useRepoRefs(
  repoId: string,
  {
    preview = false,
    ownerPubkey,
    enabled = true,
  }: {
    preview?: boolean;
    ownerPubkey?: string | null;
    /** Hold the query until the repo announcement (and its owner) settles. */
    enabled?: boolean;
  } = {},
) {
  const queryClient = useQueryClient();
  const owner = ownerPubkey ? ownerPubkey.toLowerCase() : null;
  const mockRefs: RepoRefs = {
    branches: ["main"],
    tags: ["v0.1.0"],
    head: { ref: "main", sha: "a".repeat(40) },
  };

  return useQuery({
    queryKey: preview
      ? ["repo-refs", "mock", repoId]
      : ["repo-refs", repoId, owner],
    queryFn: preview
      ? async () => mockRefs
      : ({ signal }) =>
          // Buzz signs authoritative kind:30618 events with the relay keypair
          // (crates/buzz-relay/src/api/git/manifest_event.rs); fetchRepoRefs
          // scopes the query to it so ReposWrite holders cannot spoof refs.
          fetchRepoRefs(repoId, owner, {
            getRelaySelf: () =>
              queryClient.fetchQuery({
                queryKey: ["relay-self"],
                queryFn: ({ signal: selfSignal }) =>
                  fetchRelaySelfPubkey(relayHttpBaseUrl(), {
                    signal: selfSignal,
                  }),
                staleTime: RELAY_SELF_STALE_MS,
              }),
            queryEvents: (filter) => queryEvents(relayWsUrl(), filter),
            signal,
          }),
    initialData: preview ? mockRefs : undefined,
    enabled: preview || enabled,
    staleTime: 60_000,
  });
}
