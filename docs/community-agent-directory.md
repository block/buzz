# Community agent directory

`BUZZ_V1_ENABLED=true` enables the directory on supported relays. The
directory uses the accessory API's [discovery and signed request
rules](buzz-v1-activity.md#discovery-and-identity). It is an addition to
version 2: NIP-11 `supported_extensions` lists `buzz-v1-community-agents`
wherever `buzz_v1` is served. A client offers the directory only where that
name is listed, so it never asks a relay without it.

`GET /buzz/v1/community/agents?limit=50&after=<hex-pubkey>` lists known
owner-linked agents for the signed community owner or admin. The host
selects the community. Each page uses current writer-side role, roster,
and ban state. Entries require an active owner on the roster and a verified
owner link. Direct members are on the regular roster. An active ban on the
agent or its owner excludes the entry. A write-only timeout leaves it visible.

The page is empty if the community admits users without membership or if
neither NIP-OA nor enforced NIP-FI supports admission through an owner.
A verified link records the ownership relationship. It carries no admission
history, live presence, or assertion validity for a particular connection.

The response has `agents` and `next_cursor`. Entries contain `pubkey`,
`owner_pubkey`, `display_name` (nullable), `profile_created_at`, and
`profile_updated_at`. The timestamps describe the profile row. The default
limit is 50 and the maximum is 100. Omit `after` on the first request and
send the returned `next_cursor` as `after` until it is null. Sign each
page's exact URL with a fresh NIP-98 proof. HEAD requires a proof for HEAD.
