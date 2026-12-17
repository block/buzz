/**
 * Shared resolver for the `(owner, repoName, defaultRef)` triple every
 * repo-scoped page needs. Combines the NIP-34 announcement (`useRepo`) with
 * the refs query (`useRepoRefs`) so callers don't duplicate that wiring.
 *
 * `defaultRef` falls back to `"main"` until refs load, matching the
 * pre-existing behaviour in `RepoDetailPage`. `error` reports the repo
 * announcement error first, then a refs error (e.g. the relay could not
 * provide a trusted `self` pubkey), so callers never treat a failed refs
 * lookup as an empty repository.
 */
import { useRepo } from "./use-repos";
import { useRepoRefs } from "./use-repo-refs";

export interface RepoContext {
  owner: string;
  repoName: string;
  defaultRef: string;
  isLoading: boolean;
  error: Error | null;
}

export function useRepoContext(
  repoId: string,
  { preview = false } = {},
): RepoContext {
  const {
    data: repo,
    isLoading: repoLoading,
    error: repoError,
  } = useRepo(repoId, { preview });
  const {
    data: refs,
    isLoading: refsLoading,
    error: refsError,
  } = useRepoRefs(repoId, {
    ownerPubkey: repo?.owner,
    preview,
    enabled: repo !== undefined,
  });

  return {
    owner: repo?.owner ?? "",
    repoName: repo?.id ?? "",
    defaultRef: refs?.head?.ref ?? "main",
    isLoading: repoLoading || refsLoading,
    error: repoError ?? refsError ?? null,
  };
}
