/**
 * Unit tests for the production kind:30618 ref-state resolution. Run with:
 *   pnpm --dir web test:unit
 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  fetchRepoRefs,
  parseRepoState,
  selectAuthoritativeRepoState,
} from "./repo-refs.ts";

const RELAY = "b".repeat(64);
const OWNER = "c".repeat(64);
const ATTACKER = "d".repeat(64);
const REPO = "myrepo";

let nextId = 0;
function stateEvent({
  pubkey,
  createdAt,
  head = "main",
  refs = {},
  kind = 30618,
  d = REPO,
}) {
  nextId += 1;
  return {
    id: nextId.toString(16).padStart(64, "0"),
    pubkey,
    kind,
    created_at: createdAt,
    tags: [
      ["d", d],
      ...Object.entries(refs).map(([name, sha]) => [name, sha]),
      ...(head ? [["HEAD", `ref: refs/heads/${head}`]] : []),
    ],
  };
}

function deps({ relaySelf = RELAY, events = [], filters = [] } = {}) {
  return {
    getRelaySelf: async () => relaySelf,
    queryEvents: async (filter) => {
      filters.push(filter);
      return events;
    },
  };
}

test("fetchRepoRefs fails closed when relay self is unavailable", async () => {
  for (const relaySelf of [null, "not-a-key"]) {
    const filters = [];
    await assert.rejects(
      fetchRepoRefs(REPO, OWNER, deps({ relaySelf, filters })),
      /refusing unscoped kind:30618 query/,
    );
    assert.equal(filters.length, 0, "must not issue any query");
  }
});

test("fetchRepoRefs propagates relay self lookup failures", async () => {
  const filters = [];
  await assert.rejects(
    fetchRepoRefs(REPO, OWNER, {
      getRelaySelf: async () => {
        throw new Error("Relay NIP-11 request failed: HTTP 503");
      },
      queryEvents: async (filter) => {
        filters.push(filter);
        return [];
      },
    }),
    /HTTP 503/,
  );
  assert.equal(filters.length, 0);
});

test("fetchRepoRefs scopes the query to relay self and owner", async () => {
  const filters = [];
  await fetchRepoRefs(REPO, OWNER.toUpperCase(), deps({ filters }));
  assert.deepEqual(filters, [
    { kinds: [30618], authors: [RELAY, OWNER], "#d": [REPO] },
  ]);

  const relayOnly = [];
  await fetchRepoRefs(REPO, undefined, deps({ filters: relayOnly }));
  assert.deepEqual(relayOnly, [
    { kinds: [30618], authors: [RELAY], "#d": [REPO] },
  ]);
});

test("fetchRepoRefs ignores events from untrusted authors", async () => {
  const refs = await fetchRepoRefs(
    REPO,
    OWNER,
    deps({
      events: [
        stateEvent({
          pubkey: ATTACKER,
          createdAt: 999,
          head: "evil",
          refs: { "refs/heads/evil": "e".repeat(40) },
        }),
      ],
    }),
  );
  assert.deepEqual(refs, { branches: [], tags: [], head: null });
});

test("fetchRepoRefs prefers the newest relay-signed event and never merges", async () => {
  const events = [
    stateEvent({
      pubkey: OWNER,
      createdAt: 300,
      head: "owner-main",
      refs: { "refs/heads/owner-main": "0".repeat(40) },
    }),
    stateEvent({
      pubkey: RELAY,
      createdAt: 100,
      head: "main",
      refs: {
        "refs/heads/main": "1".repeat(40),
        "refs/heads/deleted": "9".repeat(40),
      },
    }),
    stateEvent({
      pubkey: RELAY.toUpperCase(),
      createdAt: 200,
      head: "dev",
      refs: {
        "refs/heads/main": "2".repeat(40),
        "refs/heads/dev": "3".repeat(40),
        "refs/tags/v1": "4".repeat(40),
      },
    }),
  ];
  const refs = await fetchRepoRefs(REPO, OWNER, deps({ events }));
  assert.deepEqual(refs, {
    branches: ["main", "dev"],
    tags: ["v1"],
    head: { ref: "dev", sha: "3".repeat(40) },
  });
});

test("fetchRepoRefs falls back to the newest owner-signed event", async () => {
  const events = [
    stateEvent({
      pubkey: OWNER,
      createdAt: 100,
      refs: {
        "refs/heads/main": "1".repeat(40),
        "refs/heads/old": "5".repeat(40),
      },
    }),
    stateEvent({
      pubkey: OWNER,
      createdAt: 200,
      refs: { "refs/heads/main": "2".repeat(40) },
    }),
    stateEvent({
      pubkey: ATTACKER,
      createdAt: 300,
      refs: { "refs/heads/main": "6".repeat(40) },
    }),
  ];
  const refs = await fetchRepoRefs(REPO, OWNER, deps({ events }));
  assert.deepEqual(refs, {
    branches: ["main"],
    tags: [],
    head: { ref: "main", sha: "2".repeat(40) },
  });
});

test("selectAuthoritativeRepoState ignores other kinds and d tags", () => {
  const wrongKind = stateEvent({ pubkey: RELAY, createdAt: 500, kind: 30617 });
  const wrongRepo = stateEvent({ pubkey: RELAY, createdAt: 400, d: "other" });
  const good = stateEvent({ pubkey: RELAY, createdAt: 100 });
  assert.equal(
    selectAuthoritativeRepoState([wrongKind, wrongRepo, good], REPO, RELAY),
    good,
  );
  assert.equal(
    selectAuthoritativeRepoState([wrongKind, wrongRepo], REPO, RELAY),
    null,
  );
});

test("selectAuthoritativeRepoState ignores owner events when owner is unknown", () => {
  const owner = stateEvent({ pubkey: OWNER, createdAt: 100 });
  assert.equal(selectAuthoritativeRepoState([owner], REPO, RELAY), null);
  assert.equal(
    selectAuthoritativeRepoState([owner], REPO, RELAY, OWNER),
    owner,
  );
});

test("parseRepoState reads HEAD and refs from a single event", () => {
  const event = stateEvent({
    pubkey: RELAY,
    createdAt: 1,
    head: "main",
    refs: {
      "refs/heads/main": "a".repeat(40),
      "refs/tags/v0.1.0": "b".repeat(40),
    },
  });
  assert.deepEqual(parseRepoState(event), {
    branches: ["main"],
    tags: ["v0.1.0"],
    head: { ref: "main", sha: "a".repeat(40) },
  });
  assert.deepEqual(
    parseRepoState(stateEvent({ pubkey: RELAY, createdAt: 1, head: null })),
    { branches: [], tags: [], head: null },
  );
});
