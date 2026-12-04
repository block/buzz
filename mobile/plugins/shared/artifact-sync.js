import { bridge } from "./bridge.js";

const tag = (e, name) => e.tags.find((t) => t[0] === name)?.[1];

// Same view contract as desktop's session.artifacts.sync: snapshot(),
// subscribe(listener), dispose(). A NIP-AR sync: a REQ with artifact "current"
// streams every head, then EOSE marks the complete set; after it, each change
// arrives as its new head (or a kind 45011 removal). The set is replaced only
// at EOSE. Any later EOSE (a reconnect replay) or retry means the stream may
// have missed something, so it starts a fresh sync after a jittered backoff.
export function artifactSync(filter) {
  let snap = { status: "loading", events: [] };
  const listeners = new Set();
  const set = (next) => { snap = next; listeners.forEach((l) => l()); };
  let stop = null, timer = null, disposed = false, failures = 0, generation = 0;
  const removed = (e) => e.kind === 45011 || tag(e, "op") === "delete"
    || !filter["#h"].includes(tag(e, "h"))
    || (filter["#type"] && !filter["#type"].includes(tag(e, "type")));
  const key = (e) => `${tag(e, "h")}:${tag(e, "d")}`;
  const start = async () => {
    const mine = ++generation;
    stop?.(); stop = null;
    const pending = new Map();
    let committed = null;
    const publish = () => set({ status: "live", events: [...committed.values()] });
    const restart = (reason) => {
      if (mine !== generation || disposed) return;
      generation++;
      stop?.(); stop = null;
      failures++;
      const delay = Math.min(30000, 500 * 2 ** failures) * (0.5 + Math.random());
      set({ ...snap, status: "stale", error: reason });
      timer = setTimeout(start, delay);
    };
    const onEvent = (e) => {
      if (mine !== generation) return;
      const target = committed ?? pending;
      if (removed(e)) target.delete(key(e)); else target.set(key(e), e);
      if (committed) publish();
    };
    const onStatus = (status, message) => {
      if (mine !== generation) return;
      if (status === "ready" && !committed) { committed = pending; failures = 0; publish(); }
      else restart(status === "closed" ? message : `resync (${status})`);
    };
    try {
      const s = await bridge.subscribe({ ...filter, artifact: "current", limit: null }, onEvent, onStatus);
      if (mine !== generation || disposed) s(); else stop = s;
    } catch (error) {
      restart(String(error.message ?? error));
    }
  };
  start();
  return {
    snapshot: () => snap,
    subscribe(l) { listeners.add(l); return () => listeners.delete(l); },
    dispose() { disposed = true; generation++; clearTimeout(timer); stop?.(); },
  };
}
