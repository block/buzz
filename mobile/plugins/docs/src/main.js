// Docs for Buzz mobile, read-only: the same docs as buzz-app's bundled Docs
// plugin, parsed by its own model (vendored at a pinned commit).
import { marked } from "marked";
import DOMPurify from "dompurify";
import { bridge } from "../../shared/bridge.js";
import { artifactSync } from "../../shared/artifact-sync.js";
import { DOC_KIND, DOC_LABEL, DOC_PAGE, DOC_TYPE, UUID, docTag, independentDocStorage, parseDoc }
  from "../vendor/buzz-app/bundled/docs/model.ts";

const $ = (sel) => document.querySelector(sel);
const esc = (s) => String(s).replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);
const state = { viewer: null, docs: new Map(), names: new Map(), open: null, query: "", live: "loading" };

// Same discovery as buzz-app's discoverDocs: each doc has its own system channel,
// signed by the relay, labelled buzz.docs and buzz.docs.<doc id>.
async function discover(relayAuthor) {
  const metadata = await bridge.call("query", { filters: [{
    kinds: [39000], authors: [relayAuthor], "#t": ["system"], limit: DOC_PAGE,
  }] });
  return metadata.flatMap((event) => {
    const channel = docTag(event, "d");
    const label = event.tags.find(([k, v]) => k === "t" && v?.startsWith(`${DOC_LABEL}.`));
    const id = label?.[1]?.slice(DOC_LABEL.length + 1);
    const address = channel && UUID.test(channel) && id && UUID.test(id) ? { id, channel } : undefined;
    return address && independentDocStorage(address, event) ? [address] : [];
  });
}

async function loadNames(pubkeys) {
  const missing = [...new Set(pubkeys)].filter((p) => !state.names.has(p));
  if (!missing.length) return;
  missing.forEach((p) => state.names.set(p, null));
  const events = await bridge.call("query", { filters: [{ kinds: [0], authors: missing, limit: missing.length }] });
  for (const e of events) {
    try { const m = JSON.parse(e.content); state.names.set(e.pubkey, m.display_name || m.name || null); } catch {}
  }
  render();
}
const nameOf = (pk) => (pk === state.viewer ? "You" : state.names.get(pk) || `${pk.slice(0, 8)}…`);

const ago = (t) => {
  const s = Math.max(0, Date.now() / 1000 - t);
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  if (s < 86400 * 7) return `${Math.floor(s / 86400)}d ago`;
  return new Date(t * 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });
};
const preview = (md) => md.replace(/^#.*$/m, "").replace(/[#>*_`~|\[\]]/g, "").replace(/\(\S+\)/g, "")
  .replace(/\s+/g, " ").trim().slice(0, 160);

const fresh = new Set();
function applySnapshot(events) {
  const next = new Map();
  for (const e of events) {
    const doc = parseDoc(e);
    if (!doc || doc.deleted) continue;
    const key = `${doc.channel}:${doc.id}`;
    const old = state.docs.get(key);
    if (old && old.revision !== doc.revision) fresh.add(key);
    next.set(key, doc);
  }
  state.docs = next;
  loadNames([...next.values()].map((d) => d.event.pubkey));
  render();
  setTimeout(() => { fresh.clear(); }, 1200);
}

function render() {
  const live = $("#live");
  live.className = `live ${state.live === "live" ? "on" : ""}`;
  live.lastChild.textContent = state.live === "live" ? "Live" : state.live === "stale" ? "Reconnecting" : "Loading";
  if (state.open) return renderDoc();
  $("#doc").hidden = true; $("#list").hidden = false;
  const q = state.query.toLowerCase();
  const docs = [...state.docs.values()]
    .filter((d) => !q || d.title.toLowerCase().includes(q) || d.markdown.toLowerCase().includes(q))
    .sort((a, b) => b.event.created_at - a.event.created_at);
  $("#count").textContent = state.docs.size ? `${state.docs.size} doc${state.docs.size === 1 ? "" : "s"}` : "";
  $("#items").innerHTML = docs.length ? docs.map((d) => {
    const key = `${d.channel}:${d.id}`;
    return `<button class="card${fresh.has(key) ? " fresh" : ""}" data-key="${esc(key)}">
      <div class="title">${esc(d.title)}</div>
      <div class="preview">${esc(preview(d.markdown)) || "<i>Empty</i>"}</div>
      <div class="meta">${esc(nameOf(d.event.pubkey))} · ${ago(d.event.created_at)}</div></button>`;
  }).join("") : `<div class="empty">${state.live === "loading" ? "Loading docs…"
    : q ? "No docs match." : "No docs yet. Ask an agent for one and it shows up here live."}</div>`;
}

let shownRevision = null;
function renderDoc() {
  const d = state.docs.get(state.open);
  $("#list").hidden = true; $("#doc").hidden = false;
  if (!d) { $("#body").innerHTML = `<div class="empty">This doc was deleted or you lost access.</div>`; return; }
  if (shownRevision === d.revision) return;
  const updated = shownRevision !== null;
  shownRevision = d.revision;
  $("#doc-meta").textContent = `Edited by ${nameOf(d.event.pubkey)} · ${ago(d.event.created_at)}`;
  const html = DOMPurify.sanitize(marked.parse(d.markdown, { gfm: true }), {
    FORBID_TAGS: ["style", "form", "input", "button", "iframe"], FORBID_ATTR: ["style"],
  });
  $("#body").innerHTML = html;
  if (!/^#\s/m.test(d.markdown.split("\n").find((l) => l.trim()) ?? "")) {
    $("#body").insertAdjacentHTML("afterbegin", `<h1>${esc(d.title)}</h1>`);
  }
  if (updated) toast("Updated just now");
}

let toastTimer;
function toast(text) {
  const t = $("#toast"); t.textContent = text; t.classList.add("show");
  clearTimeout(toastTimer); toastTimer = setTimeout(() => t.classList.remove("show"), 1800);
}

function openDoc(key) { state.open = key; shownRevision = null; history.pushState({ key }, ""); render(); scrollTo(0, 0); }
function closeDoc() { state.open = null; shownRevision = null; render(); }

async function main() {
  $("#items").addEventListener("click", (e) => { const c = e.target.closest(".card"); if (c) openDoc(c.dataset.key); });
  addEventListener("popstate", closeDoc);
  $("#search").addEventListener("input", (e) => { state.query = e.target.value; render(); });
  $("#body").addEventListener("click", (e) => {
    const a = e.target.closest("a[href]");
    if (!a) return;
    e.preventDefault();
    if (/^https?:/i.test(a.href)) bridge.call("openUrl", { url: a.href }).catch(() => {});
    else toast("That link opens in Buzz desktop for now");
  });
  setInterval(() => { if (!state.open) render(); }, 60000);

  state.viewer = (await bridge.call("whoami")).pubkey;
  // Show the last live set right away (and offline); the sync replaces it.
  const cached = await bridge.call("cacheGet").catch(() => null);
  if (cached) { try { applySnapshot(JSON.parse(cached)); } catch {} }
  let view = null;
  const refresh = async () => {
    let addresses;
    try {
      // Only the relay's own signature makes a channel a doc's storage.
      const { relayAuthor } = await bridge.call("whoami");
      if (!relayAuthor) throw new Error("Couldn't reach the relay");
      addresses = await discover(relayAuthor);
    } catch (error) {
      if (!state.docs.size) throw error;
      state.live = "stale"; render(); return;
    }
    view?.dispose();
    if (!addresses.length) {
      state.live = "live"; applySnapshot([]);
      bridge.call("cacheSet", { value: "[]" }).catch(() => {});
      return;
    }
    view = artifactSync({ kinds: [DOC_KIND], "#h": [...new Set(addresses.map((a) => a.channel))], "#type": [DOC_TYPE] });
    view.subscribe(() => {
      const snap = view.snapshot();
      state.live = snap.status;
      if (snap.status !== "live") return render();
      applySnapshot(snap.events);
      bridge.call("cacheSet", { value: JSON.stringify(snap.events) }).catch(() => {});
    });
  };
  await refresh();
  // A doc created elsewhere gets a new channel; look again when the page comes back.
  document.addEventListener("visibilitychange", () => { if (!document.hidden) refresh(); });
}
main().catch((error) => { $("#items").innerHTML = `<div class="empty">Couldn't load docs: ${esc(error.message ?? error)}</div>`; });
