const OPEN_PREFIX = "/open/";

type NavigationForm = {
  /**
   * `none`: nothing after the host; `ids`: a channel and an optional
   * 64-character hex message id; `new`: exactly the segment `new`.
   */
  path: "none" | "ids" | "new";
  /** Query keys that must appear exactly once. */
  required: readonly string[];
  /** Query keys that may appear at most once. */
  optional: readonly string[];
  /** Query keys whose value must be 64-character hex. */
  hex: readonly string[];
  /** Query keys whose value must be lowercase 64-character hex. */
  lowerHex?: readonly string[];
};

export type OpenLink = { href: string; opensInMobileApp: boolean };

/**
 * `buzz://` navigation hosts and the fields each needs. Each opens a
 * destination in the selected community. Keep in sync with `parseBuzzLink` in
 * block/buzz-app src/features/navigation/buzz-links.ts and the navigation arms
 * of `handle_deep_link_url` in desktop/src-tauri/src/deep_link.rs.
 * `opensInMobileApp` mirrors lib/shared/deeplink/deep_link.dart in block/buzz-mobile.
 * `dm/new` opens a New message draft addressed to `to` and sends nothing; only
 * Buzz 1.0 (block/buzz-app) reads it, so the Buzz 0.X desktop app and mobile
 * don't.
 */
const NAVIGATION_HOSTS = new Map<string, NavigationForm>([
  [
    "message",
    {
      path: "none",
      required: ["channel", "id"],
      optional: ["thread"],
      hex: ["id", "thread"],
    },
  ],
  ["channel", { path: "ids", required: [], optional: [], hex: [] }],
  [
    "repo",
    {
      path: "none",
      required: ["owner", "d"],
      optional: ["tab", "commit"],
      hex: ["owner"],
    },
  ],
  [
    "pr",
    {
      path: "none",
      required: ["owner", "d", "id"],
      optional: [],
      hex: ["owner", "id"],
    },
  ],
  [
    "issue",
    {
      path: "none",
      required: ["owner", "d", "id"],
      optional: [],
      hex: ["owner", "id"],
    },
  ],
  [
    "dm",
    { path: "new", required: ["to"], optional: [], hex: [], lowerHex: ["to"] },
  ],
]);

const UUID =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;
const HEX_64 = /^[0-9a-f]{64}$/i;
const LOWER_HEX_64 = /^[0-9a-f]{64}$/;

function decodedHex64(segment: string) {
  try {
    return HEX_64.test(decodeURIComponent(segment));
  } catch {
    return false;
  }
}

function pathFits(form: NavigationForm, segments: string[]) {
  if (form.path === "new")
    return segments.length === 1 && segments[0] === "new";
  if (form.path === "none")
    return segments.length === 0 || (segments.length === 1 && !segments[0]);
  const [channel, message] = segments;
  return (
    segments.length >= 1 &&
    segments.length <= 2 &&
    channel !== "" &&
    (message === undefined || decodedHex64(message))
  );
}

const MOBILE_MESSAGE_KEYS = new Set(["channel", "id", "thread"]);

function opensInMobileApp(host: string, segments: string[], search: string) {
  if (host === "channel")
    return !search && segments.length === 1 && UUID.test(segments[0]);
  if (host !== "message" || segments.length > 0) return false;
  const params = new URLSearchParams(search);
  const keys = [...params.keys()];
  const thread = params.get("thread");
  return (
    keys.every((key) => MOBILE_MESSAGE_KEYS.has(key)) &&
    new Set(keys).size === keys.length &&
    UUID.test(params.get("channel") ?? "") &&
    HEX_64.test(params.get("id") ?? "") &&
    (thread === null || HEX_64.test(thread))
  );
}

function queryFits(form: NavigationForm, search: string) {
  const params = new URLSearchParams(search);
  const pattern = (key: string) =>
    form.lowerHex?.includes(key)
      ? LOWER_HEX_64
      : form.hex.includes(key)
        ? HEX_64
        : null;
  const valid = (key: string) =>
    params
      .getAll(key)
      .every((value) => value && (pattern(key)?.test(value) ?? true));
  return (
    form.required.every(
      (key) => params.getAll(key).length === 1 && valid(key),
    ) &&
    form.optional.every((key) => params.getAll(key).length <= 1 && valid(key))
  );
}

/**
 * Maps `/open/<rest>` to `buzz://<rest>`, keeping path and query byte for
 * byte. Anything but a navigation link with its required fields yields
 * `null`, so this public page never forwards invite, authorization or install
 * links, nor links the app would ignore. Unknown query keys pass through, as
 * the desktop app ignores them.
 */
export function openLinkFromUrl(
  pathname: string,
  search: string,
): OpenLink | null {
  if (!pathname.startsWith(OPEN_PREFIX)) return null;
  const rest = pathname.slice(OPEN_PREFIX.length);
  const [host = "", ...segments] = rest.split("/");
  const form = NAVIGATION_HOSTS.get(host);
  if (!form || !pathFits(form, segments) || !queryFits(form, search))
    return null;
  return {
    href: `buzz://${rest}${search}`,
    opensInMobileApp: opensInMobileApp(host, segments, search),
  };
}
