import { useQuery } from "@tanstack/react-query";
import { queryEvents } from "@/shared/lib/nostr-client";
import { fetchRelaySelfPubkey } from "@/shared/lib/relay-self";
import { relayHttpBaseUrl, relayWsUrl } from "@/shared/lib/relay-url";
import { fetchRepoRefs, type RepoRefs } from "./repo-refs";

export type { RepoRefs } from "./repo-refs";

export function useRepoRefs(
  repoId: string,
  {
    preview = false,
    ownerPubkey,
  }: { preview?: boolean; ownerPubkey?: string | null } = {},
) {
  const mockRefs: RepoRefs = {
    branches: ["main"],
    tags: ["v0.1.0"],
    head: { ref: "main", sha: "a".repeat(40) },
  };

  return useQuery({
    queryKey: preview
      ? ["repo-refs", "mock", repoId]
      : ["repo-refs", repoId, ownerPubkey ?? null],
    queryFn: preview
      ? async () => mockRefs
      : () =>
          // Buzz signs authoritative kind:30618 events with the relay keypair
          // (crates/buzz-relay/src/api/git/manifest_event.rs); fetchRepoRefs
          // scopes the query to it so ReposWrite holders cannot spoof refs.
          fetchRepoRefs(repoId, ownerPubkey, {
            getRelaySelf: (signal) =>
              fetchRelaySelfPubkey(relayHttpBaseUrl(), { signal }),
            queryEvents: (filter) => queryEvents(relayWsUrl(), filter),
          }),
    initialData: preview ? mockRefs : undefined,
    staleTime: 60_000,
  });
}
