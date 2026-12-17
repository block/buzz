/**
 * Unit tests for the production relay-self helpers. Run with:
 *   pnpm --dir web test:unit
 */
import assert from "node:assert/strict";
import test from "node:test";

import {
  fetchRelaySelfPubkey,
  parseRelaySelfPubkey,
  trustedRepoRefAuthors,
} from "./relay-self.ts";

const RELAY = "b".repeat(64);
const OWNER = "c".repeat(64);

function fakeFetch(response, calls = []) {
  return async (input, init) => {
    calls.push({ input, init });
    if (response instanceof Error) throw response;
    return {
      ok: response.status >= 200 && response.status < 300,
      status: response.status,
      json: async () => {
        if (response.body instanceof Error) throw response.body;
        return response.body;
      },
    };
  };
}

test("parseRelaySelfPubkey accepts lowercase hex", () => {
  const pk = "a".repeat(64);
  assert.equal(parseRelaySelfPubkey(pk), pk);
});

test("parseRelaySelfPubkey normalizes uppercase", () => {
  const pk = "AB".repeat(32);
  assert.equal(parseRelaySelfPubkey(pk), pk.toLowerCase());
});

test("parseRelaySelfPubkey rejects invalid values", () => {
  assert.equal(parseRelaySelfPubkey(null), null);
  assert.equal(parseRelaySelfPubkey(undefined), null);
  assert.equal(parseRelaySelfPubkey("short"), null);
  assert.equal(parseRelaySelfPubkey("g".repeat(64)), null);
  assert.equal(parseRelaySelfPubkey(123), null);
});

test("trustedRepoRefAuthors requires relay self and dedupes owner", () => {
  assert.deepEqual(trustedRepoRefAuthors(RELAY), [RELAY]);
  assert.deepEqual(trustedRepoRefAuthors(RELAY, OWNER), [RELAY, OWNER]);
  assert.deepEqual(trustedRepoRefAuthors(RELAY, RELAY.toUpperCase()), [RELAY]);
  assert.deepEqual(trustedRepoRefAuthors(RELAY, "not-a-key"), [RELAY]);
  assert.deepEqual(trustedRepoRefAuthors(RELAY.toUpperCase(), null), [RELAY]);
});

test("trustedRepoRefAuthors throws on an invalid relay self", () => {
  assert.throws(() => trustedRepoRefAuthors("", OWNER), /relay `self`/);
  assert.throws(() => trustedRepoRefAuthors("not-a-key", OWNER));
});

test("fetchRelaySelfPubkey GETs /info and returns normalized self", async () => {
  const calls = [];
  const controller = new AbortController();
  const self = await fetchRelaySelfPubkey("https://relay.example/", {
    fetch: fakeFetch(
      { status: 200, body: { self: RELAY.toUpperCase() } },
      calls,
    ),
    signal: controller.signal,
  });
  assert.equal(self, RELAY);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].input, "https://relay.example/info");
  assert.equal(calls[0].init.headers.Accept, "application/nostr+json");
  assert.equal(calls[0].init.signal, controller.signal);
});

test("fetchRelaySelfPubkey returns null for a 2xx document without self", async () => {
  for (const body of [{}, { self: "nope" }, null]) {
    const self = await fetchRelaySelfPubkey("https://relay.example", {
      fetch: fakeFetch({ status: 200, body }),
    });
    assert.equal(self, null);
  }
});

test("fetchRelaySelfPubkey rejects non-2xx responses with the status", async () => {
  for (const status of [404, 503]) {
    await assert.rejects(
      fetchRelaySelfPubkey("https://relay.example", {
        fetch: fakeFetch({ status, body: { self: RELAY } }),
      }),
      new RegExp(`HTTP ${status}`),
    );
  }
});

test("fetchRelaySelfPubkey rejects network and malformed-document failures", async () => {
  await assert.rejects(
    fetchRelaySelfPubkey("https://relay.example", {
      fetch: fakeFetch(new TypeError("network down")),
    }),
    /network down/,
  );
  await assert.rejects(
    fetchRelaySelfPubkey("https://relay.example", {
      fetch: fakeFetch({ status: 200, body: new SyntaxError("bad json") }),
    }),
    /bad json/,
  );
});
