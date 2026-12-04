const bridge = (() => {
  const pending = new Map();
  const listeners = new Map();
  let seq = 0;
  window.__buzzHost = {
    reply(id, ok, value) {
      const p = pending.get(id);
      if (!p) return;
      pending.delete(id);
      ok ? p.resolve(value) : p.reject(new Error(String(value)));
    },
    event(subId, event) { listeners.get(subId)?.onEvent(event); },
    status(subId, status, message) { listeners.get(subId)?.onStatus?.(status, message); },
  };
  const call = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++seq;
    pending.set(id, { resolve, reject });
    BuzzHost.postMessage(JSON.stringify({ id, method, params }));
  });
  // With onStatus, the subscription is a NIP-AR sync: the host also reports
  // "ready" (each EOSE), "retrying" and "closed".
  const subscribe = async (filter, onEvent, onStatus) => {
    const subId = `s${++seq}`;
    listeners.set(subId, { onEvent, onStatus });
    await call("subscribe", { subId, filter, sync: !!onStatus });
    return () => { listeners.delete(subId); call("unsubscribe", { subId }); };
  };
  return { call, subscribe };
})();
export { bridge };
