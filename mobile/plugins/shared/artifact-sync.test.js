// node --test mobile/plugins/shared
import assert from "node:assert/strict";
import { test } from "node:test";

// The app side of the bridge: records requests and answers them at once.
const requests = [];
globalThis.window = globalThis;
globalThis.BuzzHost = {
  postMessage(message) {
    const request = JSON.parse(message);
    requests.push(request);
    queueMicrotask(() => window.__buzzHost.reply(request.id, true, null));
  },
};
const { artifactSync } = await import("./artifact-sync.js");

const doc = (d, revision, extra = []) => ({
  id: `${d}-${revision}`, kind: 45010,
  tags: [["h", "c1"], ["d", d], ["type", "buzz.doc"], ...extra],
});
const tick = () => new Promise((r) => setImmediate(r));
const lastSubscribe = () => requests.filter((r) => r.method === "subscribe").at(-1).params;
const host = (subId) => ({
  event: (e) => window.__buzzHost.event(subId, e),
  status: (s, m) => window.__buzzHost.status(subId, s, m),
});

test("a sync commits at EOSE, follows changes and resyncs after a gap", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const view = artifactSync({ kinds: [45010], "#h": ["c1"], "#type": ["buzz.doc"] });
  await tick();
  const first = lastSubscribe();
  assert.deepEqual(first.filter, {
    kinds: [45010], "#h": ["c1"], "#type": ["buzz.doc"], artifact: "current", limit: null,
  });
  assert.equal(first.sync, true);
  const relay = host(first.subId);

  // Nothing shows until the set is complete.
  relay.event(doc("a", 1));
  relay.event(doc("b", 1));
  assert.equal(view.snapshot().status, "loading");
  relay.status("ready");
  assert.deepEqual(view.snapshot().events.map((e) => e.id), ["a-1", "b-1"]);

  // After EOSE each new head replaces its doc, and a delete removes it.
  relay.event(doc("a", 2));
  relay.event(doc("b", 2, [["op", "delete"]]));
  assert.deepEqual(view.snapshot().events.map((e) => e.id), ["a-2"]);

  // A later EOSE or a retry means events may be missing: go stale, keep the
  // last set, and start a fresh sync after the backoff.
  relay.status("retrying");
  assert.equal(view.snapshot().status, "stale");
  assert.deepEqual(view.snapshot().events.map((e) => e.id), ["a-2"]);
  relay.event(doc("c", 1)); // From the old stream: ignored.
  assert.equal(requests.at(-1).method, "unsubscribe");
  t.mock.timers.tick(1500);
  await tick();
  const second = lastSubscribe();
  assert.notEqual(second.subId, first.subId);
  host(second.subId).event(doc("a", 3));
  host(second.subId).status("ready");
  assert.equal(view.snapshot().status, "live");
  assert.deepEqual(view.snapshot().events.map((e) => e.id), ["a-3"]);

  view.dispose();
  assert.equal(requests.at(-1).method, "unsubscribe");
});
