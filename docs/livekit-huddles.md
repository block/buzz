# Huddles on LiveKit

Status: contract for the implementation PR. The formal model is
[`docs/spec/LiveKitHuddle.tla`](spec/LiveKitHuddle.tla), checked by
`docs/spec/check.sh livekit` (see [Verification](#verification)).

## Summary

Huddle media runs on a self-hosted LiveKit server, deployed separately from
the relay. The relay is not a media proxy. It decides who may be in which room,
mints a short LiveKit token bound to one exact room, and later evicts. The
client takes the token straight to LiveKit.

```
  client ──(1) POST /huddle/{id}  NIP-98 + NIP-FI ──► relay ── Postgres (authority)
    │      ◄─(2) { url, token, room, admission, … } ──┘  │
    │                                                     │ (4) RoomService over HTTPS:
    └─(3) WSS + UDP/TCP/TURN, token ──► LiveKit ◄─────────┘     list, remove, update
                                         │
                                         └─(5) signed webhooks ──► relay (triggers only)
```

1. Relay: `decide` from Buzz state; mint; sweep; nothing else.
2. LiveKit: enforces the token's room and grants; holds revocation tombstones.
3. Webhooks and timers: tell the relay *when* to look, never *what* is allowed.

The relay keeps **no seat table**. LiveKit's participant list is a cache of
Buzz authority, and the sweep re-derives every participant's validity from
Buzz state with the same pure `decide` that minted it. Restarting either side
loses nothing that matters: the relay re-sweeps, and a restarted single-node
LiveKit has no participants.

The old WebSocket huddle transport (`crates/buzz-relay/src/audio/`, the
`/huddle/{id}/audio` route, mesh huddle ownership, `buzz-audio-client`) is
removed. There is no fallback: without LiveKit configured, huddles are off.

## Names

| Thing | Form | Notes |
|---|---|---|
| Admission | 32 lowercase hex (128 random bits) | One per `join`. Opaque to clients. |
| Identity | `<pubkey hex>:<admission>` | Stable across reconnects; two devices are two admissions. |
| Main room | `<prefix>:<community uuid>:<huddle uuid>` | `prefix` is `BUZZ_LIVEKIT_ROOM_PREFIX`, default `buzz`. |
| Side room | `<main room>:agent:<agent identity>` | One per seated agent admission. |

Room names never come from the client. Community is the request host's
community (row zero of [multi-tenant-conformance.md](multi-tenant-conformance.md));
the huddle is the path's channel id. Every token names exactly one nonempty
room: LiveKit skips its revocation check for a token without one
(`pkg/service/auth.go:114`). At the pinned version the join is then refused
(`no room name`, `utils.go:402`, gate G6), but that is the only thing
standing between a roomless token and any room, so we never mint one.

## Grants

Every token sets every grant explicitly. Anything not listed is false.

| Seat | roomJoin | canPublish (sources) | canSubscribe | canPublishData | canUpdateOwnMetadata |
|---|---|---|---|---|---|
| Human, main room | true | microphone | true | false | false |
| Agent, main room | true | microphone | **false** | false | false |
| Agent, its side room | true | none | true | false | false |
| Agent's owner, side room | true | microphone | **false** | false | false |

Nobody else gets a side-room seat. With `canSubscribe` false in the main room
and only its owner able to publish in the side room, an agent hears exactly its
owner. LiveKit enforces that rule, not the client.

Token claims: `sub` = identity, `video.room` = the room, `nbf` = now,
`exp` = `deadline`, and attributes the client cannot change:

- `buzz.deadline`: Unix seconds, now + 120 s at mint. The admission ends here
  unless renewed.
- `buzz.agent.deadline`: side seats only, the agent admission's deadline.
  Each admission writes only its own deadline, so a side seat ends at the
  earlier of the two and never outlives either one. A single shared
  deadline would need each renewal to read the other's, and two concurrent
  renewals would then each write the other's old value. A side seat
  without it is invalid, and the sweep removes it.
- `buzz.owner`: agent seats only, the owner pubkey from verified FI delegation
  or the verified NIP-OA tag; this also binds side-room seats.
- `buzz.parent`: the lifecycle parent validated at admission (the huddle's
  own UUID for a permanent channel). It is only a lookup hint: the sweep
  rechecks the creator-signed parent link and both scopes' current authority.
- `buzz.admitted`: Unix milliseconds when the relay began judging this
  admission. A renewal never writes it. A NIP-FI disconnect ends the seats
  admitted before it, so a seat without it counts as admitted before any.
- `buzz.fi`: when NIP-FI is on, `<issuer> <iat> [<owner hex>]
  [grant:<generation>]` of the verified assertion, with a fractional `iat`
  rounded up so a whole-second cutoff reads the same. Mint appends the owner only
  for `assertion.owner()`, never merely for a NIP-OA tag, and the grant exactly
  when the community's own allowlist (the virtual issuer) admitted the caller.
  The sweep accepts only these fields, separated by single spaces: a nonempty
  issuer without whitespace, canonical nonnegative issuance seconds, when
  present, canonical lowercase owner hex equal to `buzz.owner`, and a canonical
  grant generation if and only if the issuer is virtual.
  A mismatched owner (including any owner on a human seat) denies the seat.
  Any pod can run the same issuer-scoped deny check `nip_fi_http.rs` runs on
  requests. A virtual issuer has no deny map: its seat instead requires, in
  every NIP-FI mode, that the listed key (the owner of a delegated agent, else
  the holder) still has that exact generation. The mint locks the same row
  until it commits, and a revocation requests a sweep. A token minted just
  before a revocation can still connect after that sweep; its join webhook or
  the next tick evicts it. Owner membership fallback
  requires either `allow_nip_oa_auth`, a current grant with this verified owner
  field, or an enforcing FI mode with it. The mode is the community's, as
  requests compute it: stored requirement, shadow rollout cohort or global
  Enforce. Proofs without an owner remain readable but do not establish FI
  delegation; stopping enforcement removes a JWT issuer's fallback. Renewal refreshes the caller's proof from its new assertion
  and copies each dependent holder's complete proof without reinterpreting it.

## Wire

All requests are `POST /huddle/{channel_id}` with a JSON body, authenticated
like `/buzz/v1`: NIP-98 with payload hash, NIP-98 replay guard, NIP-FI
admission with its deny map or allowlist grant, relay membership, community ban
(`api/buzz_v1/auth.rs::authorize`). A paused relay WebSocket does not matter:
a locked phone with call audio can still make an HTTP request. The response
carries `Cache-Control: private, no-store` and is never logged, persisted or
fanned out.

| Body | Success (200) |
|---|---|
| `{"op":"join","parent_channel_id":"<uuid>"?}` | `{"grant":Grant}` |
| `{"op":"renew","admission":"…"}` | `{"deadline":<secs>}` |
| `{"op":"side_rooms","admission":"…"}` | `{"grants":[Grant…]}`: the complete current set; empty means leave all side rooms |
| `{"op":"leave","admission":"…"}` | `{}`: removes the admission from its main room and every side room |

`Grant = {url, token, room, admission, identity, deadline}`; `deadline` is
Unix seconds (the Buzz admission deadline, not token expiry). Refusals are
`403 {"error":{"code":"denied"}}`, an unknown host is `404`, and an unreadable
dependency is `503`, the shapes `/buzz/v1` already uses. A `503` from this
handler carries `Retry-After: 5`, so a client whose renewal fails at half the
default lease has time to try again. A NIP-FI refusal keeps the NIP-FI wire
contract; the guard's `503` has no `Retry-After`, and clients wait 5 s.
`parent_channel_id` is the existing ephemeral-huddle linkage check, never
authority.

Every request carries a fresh NIP-98 proof bound to the body's hash; a retry
is a new request with a new proof, never a replay of the old one.

`renew` re-runs `decide` against the current request's proof. On success it
sets `buzz.deadline` (and `buzz.fi`) with `UpdateParticipant` on its
validated main and eligible dependent seats. An ordinary lease extension
changes only attributes and has no permission revocation side effect.
An active timeout can also reduce the caller's publishing permissions.
Clients must handle loss of publishing permission and may need to republish
after the sweep restores it.

Renewal can update the caller's own side seats and, for an agent, owner seats
in its side room. Each included dependent must pass `main_seat` and
`side_decision` during that decision.
The plan freezes this set; application does not rediscover or add dependents.
A seat invalidated after the decision can receive that already-decided update,
but a new decision cannot include it while it remains invalid.
Each renewal writes the caller's own new deadline, capped by
`VerifiedAssertion::authority_deadlines()`: `buzz.deadline` on the caller's
seats, and `buzz.agent.deadline` on the seats in an agent's side room. An admission
whose deadline has passed is not renewable; the client joins again. Each seat
is a separate RPC, and a partial failure only leaves a seat at its older,
shorter deadline, which is safe; the response reports the admission's own
deadline, not an atomic renewal of every seat. Clients renew at half the
lease. A failed renew is not an eviction; the deadline is. After a `429`, a
`5xx` or a network error the client tries again until that deadline, never
scheduling a retry past it, and then joins again.
A renew is `403` while LiveKit does not hold the seat, as after a LiveKit
restart, so the client renews again once it has reconnected.
Candidate side-room names come from validated agent admissions in the main
room, without a global room listing. A successful empty participant listing
has no seats to update; a failed listing makes the decision unavailable.

An attribute change makes LiveKit refresh the token at once
(`participant.go:881-921`, `roommanager.go:652-657`), and that update can
land arbitrarily late, after a loss of authority, a removal, or the deadline
it extends. LiveKit has no compare-and-set on attributes, so nothing fences
the write: a renew decided at 119 s for a deadline of 120 s may land at 121 s
and bring the admission back to 239 s, and another pod then sees a live
deadline and may renew again. That is the client's own renewal, asked for in
time, so it is accepted rather than fenced. What bounds it: the relay decides
a renew only for a valid admission, the deadline written is absolute
(decision time + lease, never extended on apply), and the sweep removes on
any loss of authority whatever the deadline (`renew-unchecked` breaks
`Eviction`). Under T1, once renewals stop, the last seat retires within
one lease plus one sweep tick of the last renew decision. The model makes
the late write revive the deadline. The coverage check `RenewBeforeDeadline` must be violated to show it does.

`leave` removes at once, but changes no Buzz fact, so a join of the same
admission already past LiveKit's check can register afterwards and the sweep
keeps it until the deadline. After a leave, a lost join reply, or a crash,
the last mint or renew decision determines when the seat expires. The model
checks this as `Retirement`: once the deadline has passed and no renew is in
flight, the admission eventually holds no seat.

Side-room hint: when an agent is seated, the relay sends RoomService
`SendData`, reliable, topic `buzz.huddle.side-room`, empty payload, with
`destination_identities` = exactly the owner's main-room identities (never
empty: empty broadcasts, `pkg/rtc/room.go:2343-2364`). It carries no
authority. On a hint, and on every main-room reconnect, the owner's client
calls `side_rooms`.

## Authority

`decide(party, room) -> Option<Grant>` is the whole policy, a pure function
in `crates/buzz-huddle-gate`, verified with Verus (see
[Verification](#verification)). `party` is the admission's key, its community,
whether it is an agent and its owner, and `authorized`. `authorized` folds what
the relay already enforces for huddles today, each read from Postgres or the
request:

- relay membership and community ban, with publishing additionally subject to an
  active community timeout for the holder or their delegated owner;
- huddle and parent channels exist and are not archived; write role in the
  huddle and in its lifecycle parent, which the chat-only `writer` role does not
  have (the rules of `check_membership_for_admission` today, ported with their tests);
- `buzz.deadline` is in the future, and so is the deadline of every
  admission a side seat depends on;
- no active NIP-FI deny covers `buzz.fi` (fail closed while the deny set
  restores), and its allowlist grant, if it names one, is current;
- no NIP-FI disconnect this pod received in the last 240 s (twice the longest
  lease) covers `buzz.fi`, unless `buzz.admitted` is over 5 s after it arrived;
- for an agent, the FI or NIP-OA owner link, and the owner's own authority.

The sweep takes the community and huddle from the room name alone, never from
the request or webhook that triggered it. A room with another prefix is not
ours and is skipped; a room in our prefix naming an unknown or deleted
community is invalid. A side room's name embeds the agent's exact identity
and a side seat's identity is the holder's exact main identity, so another
admission of the same key cannot stand in for either.

```
mic(p)                      = none if p.timed_out, otherwise mic
decide(p, Main{c})          = p.authorized ∧ p.community = c
                              → { publish: mic(p), subscribe: ¬agent }
decide(p, Side{c, agent a}) = p.authorized ∧ a.authorized ∧ a.agent ∧ p.community = a.community = c
                              ∧ ( p = a             → { publish: none, subscribe: true }
                                | p.key = a.owner ∧ ¬p.agent → { publish: mic(p), subscribe: false } )
```

Mint calls `decide` for the requested seat. The sweep permits current
permissions that are a subset of the room's grant. Invalid authority,
malformed room names or identities, and privileges outside the room's grant
cause removal.

A timeout removes microphone permission and preserves the room's subscription
rules. A timed-out human can still listen in main. The owner's side seat and
an agent's main seat retain their existing subscription restrictions. The sweep
and a timed-out holder's renewal disable an existing microphone with
`UpdateParticipant`. The pinned LiveKit server refreshes the participant's token
and requests revocation of older tokens when updating permission. The protected
`buzz.timeout.mic` attribute lets the sweep restore a microphone it suppressed
once the timeout expires or is lifted. Publishing tracks may need to be
republished by the client.

For a human main seat that reconnects, the timeout still applies. While the
timeout remains active, a later sweep restores listen-only access once it
observes the participant and LiveKit confirms the permission update. The
pinned server's permission-update revocation uses a credential-age comparison
with 60 seconds of clock leeway ([permission update][lk-timeout-update],
[token validation][lk-timeout-validation]).
A reconnecting participant may briefly retain an earlier publishing permission.

[lk-timeout-update]: https://github.com/livekit/livekit/blob/v1.14.1/pkg/service/roomservice.go#L355-L358
[lk-timeout-validation]: https://github.com/livekit/livekit/blob/v1.14.1/pkg/service/auth.go#L140-L155

A removal may act on any fresh read; a raise requires one snapshot of
everything that authorizes it. If a delayed restore takes effect after a
new timeout is observed, a later successful sweep reapplies the active
timeout and disables the microphone again.

### Revocation

Removing a participant is `RemoveParticipant(room, identity, revoke_token_ts =
now_secs + 30)`. LiveKit then rejects every token for that identity in that
room issued before the cutoff (`roomservice.go:248-287`). Two traps:

- `revoke_token_ts` is Unix **seconds** within ±60 s of LiveKit's clock
  (`roomservice.go:266-272`), although the Rust `livekit-api` 0.11 doc comment
  says milliseconds. A unit test pins seconds.
- Without `revoke_token_ts`, a tombstone write failure is swallowed
  (`roomservice.go:278-281`), and the cutoff is now with no leeway, so a
  token issued in the last 60 s still joins (gate G2), and for an absent
  participant LiveKit writes the tombstone yet returns `not_found`
  (`roomservice.go:278-280`). Always pass it.
- The cutoff also refuses the relay's own new mints for that identity in that
  room for 30 s (gate G8). A main `join` is unaffected: it is a new admission,
  so a new identity. A side grant is not: it reuses its holder's main
  admission, so after a side removal LiveKit refuses the next side grant on
  that admission until the cutoff passes, although the relay still answers
  200. A client whose side join is refused rejoins main and requests side
  grants with the new admission; the prior identity's cutoff does not apply
  to it.
- Removal and tombstone are not atomic: the participant is gone before the
  tombstone write that can fail. Presence is therefore not the retry ledger.
  A token that survives can only rejoin, which the sweep sees and removes
  again. Token expiry is not the bound: LiveKit's refresh issues at least
  10 min (`roommanager.go:1204-1220`), so a present participant's token
  outlives our `exp`. The deadline is a sweep condition, never a token
  property. The model has a removal whose tombstone fails, with strong
  fairness per seat only for removals whose tombstone is stored.

LiveKit must run with `token_revocation.enabled: true` and a TTL above the
longest token (default `11m10s`, against 10 min for ours and LiveKit's
refreshed ones). This needs livekit-server v1.14.0 or later; the deployment
pins v1.14.1, the version the e2e gates run against. Rerun the gates before
moving the pin: line references to LiveKit here and in the code are to that
version. Revocation is load-bearing (with it off, a removed token rejoins,
gate G1), so the relay refuses to enable huddles until a startup probe shows
LiveKit enforcing it: `RemoveParticipant("<prefix>:probe", "probe",
revoke_token_ts = now_secs + 30)` on an absent participant returns Ok only when
revocation is on, and `not_found` when it is off (`roomservice.go:275-283`).
It sends the cutoff removals send, so clock skew that rejects removals fails it.
It creates no room. Each scheduled sweep pass repeats the probe on every
replica, and mint answers 503 while the latest probe fails. Joins refused
this way stay refused until after the next successful probe; the relay logs
each change of state once.

**What this does not guarantee.** A join that passed LiveKit's revocation
check before the tombstone was written can register afterwards, and LiveKit
then refreshes its token with `nbf` = now, which is after the cutoff
(`roommanager.go:799`; protocol `auth/accesstoken.go:226-227`). No number of
removals prevents that. The model's `NeverRejoinAfterRemove` check is violated
on purpose to show this race. What holds instead is **eviction**: the sweep
removes such a participant again on its join webhook, or on the next tick.
That eviction is the guarantee, with these bounds:

- **T1:** the sweep removes an invalid participant within one tick, 30 s,
  well under LiveKit's 5 min refresh interval (`roommanager.go:64`);
- **T2:** a join registers within 30 s of passing the check (LiveKit gives up
  after three attempts of 3-5 s, `rtcservice.go:419`).

Under T1 and T2 a refreshed token can only be fresh for a participant the
sweep would keep. Established media keeps flowing until removal succeeds.
T1 is an operational target under healthy dependencies. Load or outages
can delay the sweep. The compose run with a 5 s tick admitted 200 concurrent
joins in rooms of 10 and in a single room (`LK_ROOM=1000`); measured T1 maxima were
472 ms and 83 ms respectively. Those are eviction latencies, not whole-pass
sweep durations.

### The sweep

The sweep runs `valid` on LiveKit participants and removes the invalid ones.
It runs:

- on a verified `participant_joined`, `participant_left` or `room_finished`
  webhook;
- on a NIP-FI disconnect or revocation, a ban, leaving the community, an owner
  revoke, a member removal or role change, a channel visibility change or
  deletion, or a community policy change or archive;
- on a jittered 30 s tick, which also catches what nothing above reports, such
  as an archived channel.

A tick covers every `<prefix>:` room (`ListRooms`, `ListParticipants`), with
eight concurrent operations, so its work scales with all rooms on the
deployment. So does a NIP-FI disconnect or revocation, and a webhook for a room
whose name doesn't parse. Every other trigger covers only the rooms of its
community. A webhook, a member removal or a role change is swept by the pod that
handled it; if that pod dies or cannot reach RoomService, the removal waits for
the next tick. The rest are swept by every pod. A write that only adds a member,
such as joining a huddle's chat, asks for no sweep, since it ends no seat.

With Redis configured, the deployment runs one tick pass per interval. The pod
that runs it keeps a lease until one interval after the pass began. If the pass
fails, the pod gives the lease up early and waits a full interval before it
tries again, to give a healthy pod a chance to go first. A pod that finds the
lease taken tries again when it runs out. If the pod holding it stops, the lease
delays the others by at most one interval from then. Each pass is idempotent.

Each pod leaves at least 2 s between the end of a triggered pass and the start
of its next one. Triggers during that gap share the next pass, so a busy
deployment does not run full passes back to back.

A NIP-FI disconnect closes sessions even when its `until` has already passed,
and then it leaves no deny for a later pass to read. So each pod also remembers
the disconnects it received, in memory, for twice the longest lease. Until then
they end every seat admitted before they arrived, including one whose client was
reconnecting during the first pass or had not used its token yet, and refuse
its renewal. The second lease is margin for a slow mint and for clocks that
differ between pods.

Any pod may judge a seat that another one stamped, by its own clock and its own
arrival time. So the clocks of relay pods must agree within 5 s, and a
disconnect also ends the seats admitted up to 5 s after it arrived: otherwise a
seat stamped just before it by a faster pod would look newer elsewhere and
could renew there. The cost is that someone who rejoins too soon can be removed
again, more than once: until 5 s after the last pod has heard, or 10 s if that
pod's clock is the full 5 s ahead. That spares someone who signed in after a
disconnect's `revoke_through` cutoff, since it does not cover them.

A pod that restarts, or never receives a disconnect, does not know about it. If
its `until` is past, that pod can keep renewing a seat the disconnect should
have ended, unless a pod that remembers it evicts the seat first. An active deny
is durable, so a restarted pod loads it again.

The webhook endpoint is `POST /livekit/webhook`, authenticated by LiveKit’s
body-hash JWT in `Authorization`, using the configured API key and secret.
It does not use NIP-98 or a client NIP-FI assertion. Notifications coalesce
into the owned sweep worker; a notification is not discarded when another
pod holds the periodic sweep lease.

Webhooks are verified with the LiveKit API secret, and a forged, duplicated,
late or reordered webhook changes nothing: it only makes the relay look. Huddle
lifecycle events (`48101` joined, `48102` left) are signed by
the relay from verified webhooks of *valid* participants. A joined event needs
current exact participant and room SIDs. A left event references a previously
persisted relay-signed valid join and checks that the participant is absent.
The webhook ID and timestamp make retries persist the same event ID; delivery
may repeat that ID after a publish failure. Room-finished notifications publish
nothing: a presence read cannot fence a concurrent room recreation, and clients
treat `48103` as a terminal end, so it comes only from an explicit Buzz end. An empty
room does not end a huddle: the end is the creator's `48103` or the backing
channel's TTL, so clients must not wait for a relay-published end. Liveness (`48104`)
comes from `ListParticipants` after the existing authorized parent/session lookup.
It reports only a currently valid main participant, uses the LiveKit room SID
as `generation`, and returns unavailable on RoomService errors rather than
falling back to legacy media state. Join authority never comes from either.

### Starting and joining

A start (`48100`) must carry exactly one `["media","livekit"]` tag. Apps that
still use the removed audio path post a start before they connect, so without
the tag they would leave an invitation nobody can accept. The relay refuses such
a start, and any start while LiveKit is not configured or its revocation probe
fails. Over HTTP the first two are `400`; a failed probe is `503` with
`"sent": false`. All three mean this attempt wrote nothing, so the app can
archive the channel it made for the huddle. An app that lost the reply to an
earlier attempt must first check whether that start was written. An end
(`48103`) needs no tag and is accepted during an outage.

A join by a member of the parent channel adds them to a private huddle's
channel, which gives them its chat. The relay does this before it answers, so it
first asks LiveKit whether the room is full and refuses with `409 huddle_full`.
The new member can post at once on the pod that answered. Other pods drop their
cached answer as soon as they hear of the change.
Someone who is already a member still gets a grant, and LiveKit refuses them.
Two limits remain. People racing for the last seat can both become members, and
so can someone who gets a grant and never connects. They gain nothing that
joining for a moment would not give, but `48101` and the participant list never
name them: **neither shows everyone who can read a huddle's chat**.

## Configuration

| Variable | Meaning |
|---|---|
| `BUZZ_LIVEKIT_URL` | Client-facing `wss://` URL, returned in grants. Huddles are off when unset. |
| `BUZZ_LIVEKIT_API_URL` | RoomService base URL, default derived from `BUZZ_LIVEKIT_URL`. |
| `BUZZ_LIVEKIT_API_KEY`, `BUZZ_LIVEKIT_API_SECRET` | Shared with LiveKit; signs tokens, RoomService calls and webhooks. |
| `BUZZ_LIVEKIT_ROOM_PREFIX` | Room name prefix, default `buzz`. Lets one LiveKit serve several relays. |
| `BUZZ_LIVEKIT_LEASE_SECONDS` | Admission lease, default 120, allowed 1–120. Shorter values support integration tests. |
| `BUZZ_LIVEKIT_SWEEP_SECONDS` | Scheduled sweep interval, default 30, allowed 1–30. Does not change the `now + 30` revocation cutoff. |

LiveKit itself needs these room settings (`deploy/livekit/dev.yaml`; set the
same in production):

| LiveKit setting | Value | Why |
|---|---|---|
| `token_revocation.enabled` | `true` | Load-bearing; see [Revocation](#revocation). The relay's startup probe refuses to enable huddles without it. |
| `room.max_participants` | `25` | Caps seats per room. Every main-room `join` creates a new admission (side grants reuse it), so without a cap one member could open unbounded seats. It applies to every room, side rooms included, but a side room holds only its agent and its owner's admissions. Buzz agents count toward it, because their tokens never set LiveKit's agent kind. A join past the cap is refused by LiveKit, not the relay, as HTTP 500 on the signal upgrade (`room has exceeded its max participants`), so clients see a failed connect, not a `403`. The exception is a join that would also add the caller to the huddle's channel: see [Starting and joining](#starting-and-joining). |
| `room.auto_create` | `true` (LiveKit's default) | Kept. LiveKit can admit a previously issued, still-valid token into an auto-created room. Token possession alone does not determine room lifetime, and authority never depends on it: the sweep revalidates that seat as it would in any room, and removes it once it can establish the loss of authority and complete the removal. Deferrals on unavailable reads and failed removal RPCs carry over to later passes, as for any seat. Turning it off would add a `CreateRoom` call to every main and side join, and it would still allow a join into a room that is empty but not yet closed. It would not remove the room-recreation race in [the sweep](#the-sweep), because the relay would recreate the room itself. |

The executable probes LiveKit before enabling huddle requests and starts the
owned eviction task before opening listeners. A failed probe leaves huddles
unavailable and retries with backoff up to 30 seconds; the first passing probe
enables huddle requests and eviction in the same process. After that, a probe
that fails at the start of a sweep pass refuses mint until one passes again;
eviction keeps running.
FI restoration recovers independently through its existing consumer, with
admission denied while required authority is unavailable. The eviction task is
cancelled and drained on shutdown, including listener failure. Sweep concurrency
is bounded at eight; this is not evidence of the T1 timing bound under load.

From the repository root, start a local relay and LiveKit with:

```sh
docker compose --profile huddles up -d --build relay
```

Naming `relay` starts only it and its dependencies. Without it, Compose also
starts Adminer, Keycloak and Prometheus. The first build compiles the relay.
Behind a TLS-intercepting proxy, pass its CA with the `EXTRA_CA_CERTS` build
argument, as for the root `Dockerfile`. If something else already holds these
ports, remap them in an override file and set the relay's `BUZZ_LIVEKIT_URL`
and LiveKit's `rtc` ports to match. Follow startup with `docker compose logs -f
relay livekit`. The relay migrates the development database and keeps its
generated signing key in the relay data volume. Clients on this machine connect
to `ws://localhost:3000` and receive grants for `ws://localhost:7880`.
RoomService and webhooks use Compose service DNS. Signaling and media ports
bind to loopback. Stop the stack with `docker compose --profile huddles down`;
named volumes retain the data.

That stack suits the live gates and other test clients. The desktop and mobile
apps accept only `wss://` relays and media servers. To test them, put a TLS
proxy they trust in front of the relay and LiveKit, and set `RELAY_URL` and
`BUZZ_LIVEKIT_URL` to its `wss://` addresses.

## Trace and conformance

Current emitter coverage includes successful `mint` and `remove` at their
control effect boundaries, sweep manifests and listings (including failures),
keep/deny/unavailable verdicts, and authenticated leave provenance. Keeps retain
the actual decision inputs and every wire permission field. Set
`RUST_LOG=buzz::huddle_trace=debug` to emit serialized `HuddleStep` values in the
`huddle_step` log field. Mints and leaves carry the verified NIP-98 request ID.
Credentials, tokens and FI assertions are excluded. Tests compare emitted grants
with signed JWTs and replay sweep and leave journeys through the independent
checker. Table rejections at the mint boundary emit `refuse` with the actual
inputs; deadline failures are not table rejections. Verified webhooks emit
observations before lifecycle handling, including stale and room-only events.
Renewals record their frozen decision inputs and planned permissions, followed
by one update step per attempted call, including failures. Sweep permission
updates have no separate update step. The Keep records the participant's
permissions after a successful permission update. Earlier HTTP admission
refusals are outside the table-refusal trace. This stream does not establish
complete runtime conformance.

The relay emits one trace step per authority effect, at one seam (the
`livekit` module's effect calls). The independent checker in
`crates/buzz-conformance` (`check_log`) replays the whole trace; each step's
scope is its room's name. Races span requests, so traces do too. Steps
(schema 3):

| Step | Fields |
|---|---|
| `mint` | `request` (NIP-98 id), `room`, `grant`, `decision` (the `decide` inputs) |
| `refuse` | `room`, `decision`; only a table rejection (refusals before a full `decide` input, or by a later recheck, emit nothing) |
| `pass` | `pass`, `rooms` (every non-foreign room `ListRooms` returned) |
| `listing` | `scope` (pass or leave), `room`, `identities` (`null`: the call failed) |
| `keep` | `pass`, `room`, `identity`, `decision`, `seat` (LiveKit's `ParticipantPermission`, every field) |
| `deny` / `unavailable` | `pass`, `room`, `identity` |
| `leave` | `request`, `room` (main), `identity`, `rooms` (this huddle's side rooms seen) |
| `remove` | `cause` (pass or leave), `room`, `identity`, `revoke_ts_s`; successful calls only |
| `renew` | `request`, `room` (main), `identity`, `seats` (each `room`, `identity`, `decision`, `seat`, `deadline_s`) |
| `update` | `request` (its renew), `room`, `identity`, `deadline_s`; each renewal `UpdateParticipant`, recorded before sending |
| `webhook` | `event`, `identity?`, `room?`; an observation only, never cited by another step |

Replay proves, strictly by the end of the trace:

- every listed seat was judged: each pass room is listed once, and each
  listed identity gets exactly one `keep`/`deny`/`unavailable` in that pass;
- kept ⇒ the grant table covers the seat's live permissions (publishing with
  no source list, or any privilege outside the table, is never covered);
- deny or leave ⇒ a later `remove`. A leave owes its main seat, its
  tombstones in the side rooms it saw, and every other seat its own side
  rooms list;
- every `remove` is owed by the deny or leave it names, so a seat judged
  `unavailable` is not removed by that pass;
- mints and refusals agree with the table on their own inputs and name the
  room's agent; one request may mint several rooms, never one room twice;
- a `renew` (the model's `DecideRenew`; `update` is `ApplyRenew`) records
  only the caller's main seat and the caller's side seats in its own huddle (as holder or agent), each judged as a `keep` is: the
  table covers its recorded inputs and live permissions. An
  `update` must name a seat its renew recorded, with the decided deadline,
  at most once. It may land after that seat is denied (the model's late
  `ApplyRenew`); the removal stays owed. The caller's main deadline bounds
  every side deadline; `at_s` is plan completion, so no deadline is checked
  against it. A renewal never applied is legal;
- `revoke_ts_s` is seconds within 60 s of its step.

It does not prove that any deny was necessary, nor what caused a mint (that
a webhook never mints is the emitter's and the model's obligation), nor
that a decided deadline is right, nor that `main_seat`/`side_decision`
checks beyond the table (expiry, parent binding, presence) excluded a seat:
the relay tests must establish those checks separately. No step carries
`buzz.fi`. A failed removal emits nothing, so its obligation stays open until
a later pass. A process stopped by shutdown or a crash can end its trace with
open obligations from an unfinished pass or `leave`. Replay is strict only for
a trace that ends at rest. A later pass, on any pod, re-derives every seat from
LiveKit, and a leave that was cut off is retried by the client or ends at the
seat's deadline.
Bad fixtures for each live beside the existing ones.

## Verification

| Layer | What | Where |
|---|---|---|
| Design | TLA+ model: `MintAuthorized`, `CommunitySeparation`, `SidePublishOwnerOnly`, `AgentDeafInMain`, `Eviction`, `Retirement`, and the focused timeout checks for grant safety and convergence after a delayed restore. Seeded faults and coverage traces for late restore, rejoin after removal, and renewal before the deadline | `docs/spec/LiveKitHuddle.tla`. Run `docs/spec/check.sh` for the full suite or pass exact names such as `livekit-timeout`. |
| Policy | Verus proves `decide` meets the model's rules; Cargo compiles the same body | `crates/buzz-huddle-gate`, `just verify-huddle-gate` |
| Runtime | Traces replayed by the independent checker; CI fails on an illegal step | `crates/buzz-conformance` |
| System | Live e2e against the pinned livekit-server; each gate runs its failing control first | `crates/buzz-test-client/tests/e2e_livekit.rs` |

Seeded design errors and the property each must break:

| Fault | Breaks |
|---|---|
| `client-community`: room community from client input | `MintAuthorized` |
| `room-no-community`: room name without the community | `CommunitySeparation` |
| `side-unscoped`: side room grant across communities | `CommunitySeparation` |
| `empty-room`: token with no room | `CommunitySeparation` |
| `side-any-member`: any human may publish in a side room | `SidePublishOwnerOnly` |
| `agent-publishes-side`: agent may publish in its side room | `SidePublishOwnerOnly` |
| `agent-hears-main`: agent subscribes in the main room | `AgentDeafInMain` |
| `no-revocation`: remove without a tombstone | `Eviction` |
| `single-remove`: never remove a seat twice | `Eviction` |
| `sweep-main-only`: sweep skips side rooms | `Eviction` |
| `webhook-authority`: a join webhook vouches for a seat | `Eviction` |
| `no-deadline`: the sweep ignores `buzz.deadline` | `Retirement` |
| `side-agent-unbound`: a side seat outlives the agent admission | `Retirement` |
| `renew-unchecked`: renew without `decide` | `Eviction` |
| `sweep-no-main-reread`: remove using an older main listing | `NoRenewalSkewRemoval`, `NoMissingMainRemoval` |
| `sweep-no-side-reread`: reuse an expired side listing after renewal | `NoStaleSideExpiryDenial` |
| `sweep-parallel-rereads`: allow the fresh main read to precede the fresh side read | `NoFreshRenewalSkewRemoval` |

The focused sweep model samples main and side presence separately.
The configuration supplies two communities, two human keys and one agent,
but holds the authority state fixed. The check varies one side seat and
one exact main dependency in a single community. The other main dependency
stays valid, and modeled RoomService reads succeed. Relay tests cover failed
reads and their fallback behavior.
After an initial denial, the sweep reads the exact side participant before
listing its main dependencies. A renewal writes main before side, so this
order prevents one renewal from leaving the new side read ahead of the new
main read. `livekit-sweep-parallel` demonstrates the removal that parallel
reads can cause. `livekit-sweep-stale-expiry` shows why the sweep re-reads
the side too. `livekit-sweep-stale-renew` and `livekit-sweep-stale-join`
retain the original controls for stale main reads. The model assumes
monotone deadlines for this check. Two overlapping renewal requests can
write older deadlines after newer ones because their RoomService updates
have no shared write fence.

## Implementation correspondence

| Model action | Code |
|---|---|
| `MintMain`, `MintSide` | `livekit::http` (`join`, `side_rooms` ops) → `Control::mint` → `buzz_huddle_gate::decide` → token |
| `Valid` | `livekit::sweep::{main_seat, side_decision}` and `presence::authorized` (including FI owner provenance and current enforcement policy), then `buzz_huddle_gate::decide` |
| `Sweep` | `livekit::sweep` → `RoomClient::remove_participant_with_options`; a side seat’s own expiry or known attribute mismatch is checked before deferring on an unreadable main |
| `LoseAuthority` | existing ban, membership, role, archive, channel deletion and NIP-FI paths; a definitive missing huddle or parent channel denies authority |
| `Leave`, `Expire` | the `leave` op; `buzz.deadline` passing without `renew` |
| `DecideRenew(i)`, `ApplyRenew(i)`, `AbandonRenew(i)` | the `renew` op's `decide`; `UpdateParticipant` only on dependents that passed `main_seat` and `side_decision` in that decision, which writes the caller's own `buzz.deadline` or `buzz.agent.deadline` (possibly after the old one passed) and makes LiveKit refresh; or the plan dropped when the recheck, commit or old-deadline check refuses it |
| `Sweep(p, stored)` | `stored = FALSE`: the tombstone write failed after the removal |
| `Pass`, `Register`, `Refresh`, `Restart` | LiveKit server, cited per action in the model |
| `SF_vars(Sweep(p, TRUE))` for each seat in `Minted` | the webhook, hook and tick triggers above, retried for each seat |

## Follow-ups

- **Video.** Seats publish only `microphone` (`Sources { None, Mic }` in
  `buzz-huddle-gate`). Adding camera or screen share means adding a source to
  `Sources` and to the grant table, then updating `decide` and its Verus
  proof, the TLA+ grants, the conformance checker's coverage rule and
  `control::mint`'s source list, and `presence::permissions_match`, whose
  exhaustive `Sources` match maps only `None` and `Mic`. Timeout restoration
  also selects the microphone explicitly.
- **Mesh profiles.** `Profile::RealtimeMedia` and `Profile::HuddleControl` in
  `buzz-relay-mesh` have had no producer since the audio relay was removed.
  They stay until every pod runs this release, so an older pod's hello still
  decodes. After that, remove them along with their `tunnel/directory.rs` wire
  names.

## Not covered

- Media can flow between a Buzz authority change and the RoomService
  effect. Removing a seat closes existing media. Applying a timeout disables
  its microphone once the permission update succeeds. The focused timeout
  grant check groups decision and effect. A separate coverage trace models
  the delayed restore and checks that a later successful sweep corrects it.
- A LiveKit server whose clock is more than 30 s behind the relay's, or more
  than 90 s ahead: every removal then fails loudly, mint answers 503, and
  existing seats outlive their deadlines while the sweep keeps retrying.
- Relay pods whose clocks differ by more than 5 s: a disconnect with a past
  `until` can then miss a seat the faster pod admitted just before it.
- RoomService removal cannot fence its deciding reads. An exact main seat
  can reconnect between revalidation and the removal RPC
  (`livekit-sweep-unfenced`, an expected TLC counterexample). A side
  renewal already in flight can still extend the deadline after the fresh
  side read and before removal. The removal uses a 30 s future revocation
  cutoff. After the cutoff, a freshly minted token can rejoin if both main
  admissions remain valid.
  `livekit-sweep-recovery` checks eventual recovery given fair retries.
  To recover, the client rejoins main and requests side grants with the new
  admission (see [Revocation](#revocation)), backs off on transient failures,
  and stops on a terminal refusal. Total recovery time depends on
  retry timing and service availability.
- Desktop (block/buzz-app) client work, in its own PR.
