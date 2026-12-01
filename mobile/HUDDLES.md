# Mobile huddles

A relay configured with LiveKit issues admissions over signed HTTP requests;
huddles are off on a relay without it. Each phone connects directly to the returned LiveKit endpoint
for signaling and WebRTC. The app signs Buzz requests locally and keeps
LiveKit tokens in memory.

The parent channel carries creator-signed kind `48100` start and `48103` end
events. The private `stream` backing channel uses kind `9007`, `ttl=3600`, and
is hidden from the ordinary channel list only after a matching start event
links it from an accessible parent. The top-right hang-up follows Desktop's
rule: it fetches the current kind `39002` backing-channel snapshot and counts
non-`bot` members before disconnecting, submits kind `9022` when another human
remains, and otherwise publishes kind `48103` and archives with kind `9002`.
A failed count safely assumes another human is present so a transient relay
error cannot end the Huddle. Creator-only explicit
end support remains in the controller, but the current mobile UI does not
foreground a separate “End for everyone” control. On relaunch, parent event
history reconstructs the visible card without silently reopening a microphone.

## Connections

The app sends a NIP-98-signed HTTP `POST /huddle/<backing channel>` with a
JSON `join`, `renew`, `side_rooms` or `leave` operation
([contract](../docs/livekit-huddles.md)). Requests do not need the community
WebSocket, so they work while it is paused. A successful join supplies the URL,
exact room name, participant identity, admission ID, token, and admission
deadline. The app renews the admission at half its remaining lease, and a
signed leave retires it after local capture stops.

The app owns the main Room and any microphone-only Rooms for the owner’s
agents. A targeted LiveKit data hint can prompt a signed Buzz request for the
current side-room grants. The app reconciles them on main-room reconnect too,
and retries a failed reconciliation with bounded backoff while the call lasts.
A single mute control governs the microphone in every Room, including while
the main Room reconnects.

Emoji reactions remain on the shared Nostr control plane. Mobile publishes the
same ephemeral kind `24810` event as Desktop, scoped to the backing channel with
`h`, `reaction`, and `sender_name` tags (plus the optional NIP-30 `emoji` tag for
custom emoji). While a Huddle session is active, Mobile also subscribes to that
same backing-channel event stream and bursts reactions from other identities;
the sender's relay echo is ignored because its burst already plays locally.
When the sender's full-screen participant avatar is visible, that avatar is the
burst origin so authorship is spatially clear; minimized calls fall back to the
available Huddle surface. Reaction events never enter the ordinary channel
timeline.

## Device verification

On iOS, LiveKit manages the shared audio engine under the app’s background
audio mode. On Android, the app starts a microphone foreground service
after permission and holds one communication audio session for the call.
App detachment and community switching close all Rooms.

Verify these cases on physical iOS and Android devices against the local relay
and LiveKit stack:

- One microphone feeds both Rooms. Mute blocks known speech in both receivers,
  including after a full reconnect. Use RTP counters for continuity and
  receiver audio levels or decoded samples for speech.
- A side-room leave preserves the main call and the chosen receiver, speaker
  or connected headset route. A main-room leave stops both.
- A locked phone in a call receives its own credential-free hint, reconnects
  fetches the grant over signed HTTP and publishes without unlocking.
- Physical audio resumes after a network handoff or OS interruption and
  retains the prior mute intent.
