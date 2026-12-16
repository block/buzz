# Mobile push suppression

Status: requirements agreed for the first milestone. The wire contract is a separate document, not yet written. For what remains open, see [Deferred product questions and remaining design work](#deferred-product-questions-and-remaining-design-work).

Terminology is defined in [CONTEXT.md](../CONTEXT.md#notifications).

## Purpose

Keep a user's other devices quiet while they use Buzz on one device. A device that is [in use](../CONTEXT.md#in-use) suppresses [mobile push notifications](../CONTEXT.md#mobile-push-notification) to the user's other phones and tablets in each community where it holds a [session](../CONTEXT.md#suppression-session) with the relay. For a desktop, the intended behavior follows Slack's desktop-first notification model; it does not require proof that each message was visible or read. Suppression does not guarantee an alert on another device. If alerts on the device in use are disabled or silenced, the user may receive no alert on any device, including for DMs and mentions. The message remains unread, and its suppressed mobile push notification is not replayed later.

The work ships in two milestones. The rules below are the requirements for the first, which suppresses pushes and never delays one. The second will hold a suppressed push instead of discarding it, so that walking away from an unlocked device makes an alert late, not lost. Rules 13, 19, and 21 note where it will differ; this spec does not yet state its requirements.

## Agreed requirements

### Scope and responsibilities

1. Any device [in use](../CONTEXT.md#in-use) suppresses alerts on the user's other devices: desktop, phone, and tablet, in every direction. More than one device can be in use at once, and each suppresses the others. A device never suppresses itself. For phones and tablets, the relay withholds their mobile push notifications; rule 19 limits this to installations whose app shows only the messages it was sent a push for. Desktop banners and sounds are produced on the desktop, where the relay cannot withhold them, so a desktop skips its own while another of the user's devices is in use. One exception: a desktop with input in the last minute still shows its own banners and plays their sounds, so that two computers used in turn do not silence each other. What the relay tells a desktop about the user's other devices remains to be specified.

2. The native desktop app and the mobile app, on phones and tablets, originate [suppression activity signals](../CONTEXT.md#suppression-activity-signal). Browser clients do not send signals, so they suppress nothing.

3. Apply the same suppression rule to all otherwise eligible mobile push notifications for messages, including DMs, mentions, and thread replies, without special exceptions. Calls and other non-message alerts are outside this spec's initial scope.

4. The relay enforces suppression and is trusted to honor it for this feature. The push gateway remains entirely agnostic to suppression: it does not receive suppression activity signals, hold suppression state, or make suppression decisions. A relay that runs more than one node applies a session to every push for that user and community, whichever node holds the device's connection and whichever node decides the push. A node that cannot learn of sessions held on other nodes sends the push (rule 18).

5. Users need recourse if a relay mishandles or abuses push notifications. Designing that recourse is outside this spec; suppression does not promise enforcement against an uncooperative relay.

6. A future Do Not Disturb feature could expose the user's DND status to other members and potentially allow them to push through it. Both visible DND and any sender override are outside this spec; neither is an exception to the suppression rules defined here.

### Activity and eligibility

7. On a desktop, activity in another application counts while Buzz runs in the background. A phone or tablet counts only while Buzz is in the foreground and the device is unlocked. The notified conversation need not be open. Suppression does not check whether the device in use can show alerts: on a desktop, phone, or tablet, its notification permissions, Buzz alert settings, and OS Focus/Do Not Disturb modes do not affect eligibility. This is the behavior for the first milestone, to be revisited after feedback.

8. Suppression requires the device in use to hold a [session](../CONTEXT.md#suppression-session) for the relevant community, renewed over a working connection to that community. A lost connection does not end the session at once: suppression for that community stops when the session's last renewal runs out, at most 30 seconds later (rule 15), even if the user remains active on the device. A device that reconnects within that time, for example to another relay node during a deploy, keeps its session. Other connected communities may remain suppressed. The relay accepts a signal only on a WebSocket connection to that community on which the user is authenticated, and only when the signal's author is that user. It takes the community from the connection, never from anything the signal states, and a signal changes only that user's sessions in that community. The relay does not accept a signal through its HTTP event endpoint: a session belongs to a device that holds a connection. Nor does it accept one from a credential that is limited to some of the community's channels, because a session suppresses alerts for the whole community.

9. Work within existing permissions. Buzz must not request additional permissions solely to observe cursor or keyboard activity outside the app. If computer-wide activity cannot be established within existing permissions, [in-app activity](../CONTEXT.md#in-app-activity) within the desktop threshold in rule 13 suffices. Buzz need not still be focused when suppression is evaluated. Available signals still need to be established for each supported platform.

10. Any other device of the user that is in use and holds a session for the relevant community suffices to suppress a mobile push notification for that community. One device ceasing to be in use or becoming unavailable does not cancel another device's eligibility. Each session names its device, so that the relay can tell the user's devices apart and no device's own session suppresses its own alerts. The name is a random identifier that the device makes for that community. It is at most 64 bytes long, the limit the relay puts on a push lease's installation identifier, so that every lease's identifier can name a session. The relay refuses a signal whose identifier is longer. The device keeps the identifier for as long as the app stays installed, across restarts and updates, and makes a new one when the app is reinstalled, as [NIP-PL](nips/NIP-PL.md#the-lease-event) requires of a lease's identifier. Where the device has a push lease in that community, the identifier is that lease's installation identifier, and this holds for a lease registered after the device's first session: a phone or tablet that turns push on later keeps the same identifier, so its own session never suppresses its own push. The identifier is distinct per community on every kind of device, for the reason [NIP-PL](nips/NIP-PL.md#privacy-considerations) gives for a lease's installation identifier: a relay that serves more than one community must not be able to link one installation across them. The relay limits how many sessions one person may hold at once in one community, and refuses a signal that would start one more. A session that is refused suppresses nothing, so the person's devices alert as they would without it (rule 18). The device keeps signaling (rule 22), and its session starts once another has ended. The limit is no lower than the number of push leases one person may hold in a community. Its size belongs to the wire contract.

11. A device holds a session in each community it has a working connection to, regardless of which community the user is viewing, unless that community's relay does not support suppression or refuses the session (rules 10 and 22). Each community still requires its own session under rule 8. A desktop keeps a connection to each of its communities, so [desktop activity](../CONTEXT.md#desktop-activity) applies across all communities connected in that client. The desktop app must also produce banners for every community it is connected to, not only the one on screen, so that a desktop never suppresses the user's other devices in a community where it would not alert itself. That is a requirement on what the desktop app does, not an eligibility check: rule 7 still applies when its alerts are disabled or silenced. A phone or tablet that connects only to its selected community suppresses the user's other devices there and nowhere else.

12. Choosing to appear offline to other members does not stop [push suppression](../CONTEXT.md#push-suppression) while the device otherwise qualifies. [Visible presence](../CONTEXT.md#visible-presence) controls what others see; suppression controls whether the user's other devices receive alerts.

### Timing and failure behavior

13. A desktop stays [in use](../CONTEXT.md#in-use) until five minutes after the last observed user interaction; this is the [desktop inactivity](../CONTEXT.md#desktop-inactivity) threshold. A phone or tablet stays in use until two minutes after the last touch. Each client applies the threshold for its own kind of device. Resume mobile push notifications as soon as the device is no longer in use, with no [additional notification delay](../CONTEXT.md#additional-notification-delay), subject to the bounded timing tolerance in rule 17. The second milestone will hold a push that arrives while another device is in use for up to that device's threshold; that hold is the only delay it adds.

14. Locking or sleeping the computer, or quitting Buzz, immediately ends that desktop session's eligibility to suppress pushes, regardless of recent activity. On a phone or tablet, Buzz going to the background or the screen locking does the same for that device's session. So does a connection that a device closes on purpose: switching to another community on a phone or tablet, removing a community, or signing out ends that device's session in each community it leaves. The device sends a signal that ends its session on these transitions, and the session ends when the relay receives it. A renewal that the device sent before its end signal does not start the session again if the relay handles it afterwards, on whichever node. The relay remembers that the session was ended only for as long as such a renewal could still count, at most 30 seconds (rule 24). Before an intentional disconnect, the device sends the signal on the connection it is about to close, while it still holds the key that signs it, and waits a short, bounded time for the relay to accept it. The send is best effort: if the signal does not arrive, the session lapses under rule 15, at most 30 seconds after its last renewal. Detection bounds remain to be specified.

15. A session's suppression eligibility expires at most 30 seconds after the last reliable confirmation that it qualifies. The relay enforces this itself: whatever validity a renewal states, the relay counts it for no more than 30 seconds from the moment it receives it. This bounds stale suppression after an unannounced crash or loss of connectivity. Another qualifying device may still sustain suppression under rule 10. This expiry is separate from the inactivity thresholds in rule 13 and adds no grace period once the relay has been told of a lock, sleep, quit, move to the background, or intentional disconnect, or once the inactivity cutoff passes.

16. Send a [suppression renewal](../CONTEXT.md#suppression-renewal) every ten seconds while a renewal is needed. This generates about six small signals per minute per community connection of a device in use.

17. A maximum delay of five seconds past the [inactivity cutoff](../CONTEXT.md#inactivity-cutoff) set by rule 13 is acceptable to simplify network-delay handling. Reject stale signals rather than allow them to prolong suppression beyond that limit. This tolerance does not relax the separate 30-second stale-session expiry requirement; delayed signals must not extend either limit.

18. When activity or connection status is uncertain, favor sending a potentially redundant mobile push notification over withholding an alert. Rules 8, 14, and 15 bound the case where the relay cannot yet tell: a session can outlive a lost connection, a lost end signal, or a crash by at most 30 seconds, and a push may be withheld in that time.

### Queued pushes and unread state

19. Resumption applies to newly arriving messages only. Do not replay mobile push notifications for previously [suppressed messages](../CONTEXT.md#suppressed-message). A mobile push notification reaches a phone or tablet as a [wake signal](../CONTEXT.md#wake-signal), which names no message, so a device that one wakes must not show a suppressed message in its place: when it chooses what to show, it shows only messages for which the relay sent a push to that installation. The relay answers that from its record of the pushes it queued, which rule 24 bounds. A push that the relay withholds when it matches a message to the installation is never queued, so nothing records it. A push that the recheck in rule 21 discards keeps the entry it already had, which never counts as sent and does not say why. The relay answers only the person the installation belongs to, signed in to that community, and only about messages that person may still read. The relay withholds pushes only from an installation whose app shows only the messages it was sent a push for; to any other installation it sends every push as it would without suppression. How the relay learns that an installation's app does this belongs to the wire contract. Suppression does not mark a message as read; unread messages remain unread. The second milestone will change this rule: it will hold a suppressed push and may send it once the other device is no longer in use. For the first milestone the rule stands as written.

20. A push that has already left the relay may still arrive after another device comes into use. Suppression prevents subsequent pushes; it does not attempt to recall pushes already in transit.

21. Check suppression first when the relay matches a message to a phone or tablet, and do not queue a push that is withheld there. Recheck suppression immediately before sending a push queued within the relay. If suppression applies, discard that queued push rather than defer it until the other device is no longer in use. The second milestone will hold that push instead (rule 19). This does not delete the message or mark it as read.

### Privacy and activity signaling

22. For each identity and community, every device [in use](../CONTEXT.md#in-use) sends suppression activity signals while it otherwise qualifies, whether or not the user has another device that could alert. A device does not first check that a mobile installation has push enabled, and an installation's push enablement setting (rule 28) neither starts nor stops signaling. Two guards keep a signal from being broadcast to other members, which rule 23 forbids. The first: a client must send signals only to a relay that advertises support for suppression. This guard covers a relay that the client knows to be without support, which is sent no signals. It does not cover a signal that reaches a relay, or one node of a relay, without support all the same. A client reads the advertisement on a request separate from the connection that carries its signals, so the answer can be out of date or come from a different node, as during a deploy, a rollback, or a downgrade. The second guard is the signal's kind. It covers that case, and a client that does not keep to the first guard. The kind is taken from the range 40000–49999, where Buzz puts [its own kinds](../ARCHITECTURE.md#kind-ranges), and not from 20000–29999, the range for events that a relay passes on without storing. In 20000–29999 a relay accepts a kind it does not know and delivers it to every member who subscribes to that kind. In 40000–49999 it refuses a kind it does not know, without storing it or delivering it to anyone, and every released version of the relay does so. A relay or relay node without support therefore refuses a signal instead of passing it on, and rule 23 holds without relying on the advertisement. The second guard relies on how a Buzz relay treats a kind it does not know, so a relay from another project is covered by the first guard only. Because the kind is outside 20000–29999, a relay with support treats a signal as short-lived by its own handling: it never stores a signal and never delivers one to anyone (rules 23 and 24). It does not count signals against a limit on the messages a person may send. It limits signals separately, so that no client can make it check signatures or start sessions without bound, and it refuses a signal over that limit. A relay with suppression turned off does not advertise support and refuses signals, so every device alerts as it would without suppression. A client stops signaling on a connection only when the relay refuses a signal because it does not know the signal's kind or has suppression turned off. That refusal comes from the node that the signal reached, so it is a surer answer than the advertisement. After any other refusal, such as a rate limit, a limit on sessions (rule 10), a signal that arrived before sign-in finished, a stale signal (rule 17), or a fault on the relay, the client keeps signaling and sends its next renewal at the usual time. A relay with support makes the two kinds of refusal distinguishable. How a refusal states its reason belongs to the wire contract. How a relay advertises support and the exact kind number belong to the wire contract. This does not affect unrelated connection maintenance traffic or presence events governed by visible-presence settings. Signaling does not wait for evidence that another device could alert, for two reasons:

    - **A session tells the relay little that it cannot already tell.** The requests a client makes as the user works already show the relay, roughly, when that client is awake and in use. Visible presence adds more: a desktop goes `away` after ten minutes without input, and every member of the community can see it. A session is a sharper version of the same information, held in memory and seen only by the relay.
    - **Signaling only when needed would mean storing more about a user's devices.** A device would have to know whether the user has another device that could alert. A phone can be found through its push registration, but a desktop has none. Desktops would have to publish an event declaring each installation, only to decide whether to signal, and the relay would then store a record of each user's desktops that it does not keep today.

23. Suppression activity signals are sent only to the relay and must not be broadcast to other members. They must not expose a user's activity through a second visible signal when the user chooses to appear offline.

24. Cooperating relays retain only current, short-lived suppression state, with no activity history (including an equivalent history in logs or telemetry). One record lasts longer than a session: the relay's record of the pushes it queued, from which it answers which pushes it sent (rule 19). Suppression is what makes that record need a limit. Without suppression, every otherwise eligible message has an entry, so the record says nothing about when a person was at a device. With suppression, a push that the relay withholds at its first check (rule 21) has no entry, so the missing entries, set beside the messages the person received, show when another of their devices was in use. The relay therefore keeps a push's entry for two hours after its message (the hour in which the push could still reach its device, and one more as a margin), and deletes it within fifteen minutes after that, whether the push was sent or discarded. An entry does not say that a push was discarded because of suppression. The relay also deletes a person's entries when their account is erased. This is a relay behavior requirement, not a confidentiality guarantee: operators can modify relays to retain or mishandle received information.

25. Suppression activity signals must not contain input details. Short-lived, renewable validity calculated locally is the proposed mechanism, rather than reporting last user activity time.

26. Use separate events for suppression renewals and visible presence. Suppression timing and privacy must not depend on public-presence behavior. Sharing local activity detection remains an implementation option.

### Notification settings

27. No user-facing suppression override is required for the initial version.

28. Each mobile installation has its own push enablement setting for an identity and community, consistent with its distinct push lease. Disabling push on one installation must not disable it on another. Mobile OS notification permissions remain device-specific. Like desktop notification permissions, they do not affect whether a device in use suppresses the user's other devices (rule 7).

29. Preference changes require relay confirmation and do not support offline queuing. Show a pending state for up to approximately ten seconds while attempting the change. If the client knows it cannot submit the change, or receives a rejection, show failure immediately; otherwise show failure when the attempt times out. Restore the previously confirmed value and clearly explain that the change was not confirmed. For a disable attempt, state: "Could not confirm that notifications were turned off. Notifications may continue." Do not silently restore the switch or claim that a local choice stopped remote delivery. Do not retain the attempt for later submission or automatic retry, including across restart. The user may explicitly retry or pursue the separate recourse described in rule 5. A timeout does not prove the relay rejected the change; its acknowledgment may have been lost. On the next successful sync, show the relay's actual setting, even if it differs from the value restored after timeout. This flow applies only to this installation's preference (rule 28) and does not submit cached state as a new choice (rule 31).

    **Relay cooperation:** saving a disabled choice locally and retrying indefinitely cannot guarantee that an unreachable or uncooperative relay stops sending notifications. This setting therefore reports confirmed relay state and makes failure or uncertainty visible. A relay's acknowledgment is not proof of future compliance. Enforcement independent of relay cooperation belongs to the recourse work in rule 5. This is the remote-operation exception described in the [mobile vision](../VISION_MOBILE.md#experience-principles).

30. No conflict state is shown in the UI. Local blocking of incoming iOS notifications is not promised; optional best-effort Android blocking remains deferred and does not determine the installation's preference outcome.

31. Reconnecting or synchronizing cached preference state is not a new user choice and must not overwrite a newer preference for that installation. Only an explicit settings change may update its enablement preference. Different installations do not compete to set a shared enablement value.

## Behavioral examples

| Situation | Agreed outcome |
| --- | --- |
| User works in an editor; Buzz runs in the background and receives community activity | Suppress otherwise eligible mobile push notifications for that community |
| User works in another app while Buzz qualifies for suppression, but desktop alerts are disabled, blocked by OS permissions, or silenced by Focus/Do Not Disturb | Suppress mobile push notifications even though no device may alert; the message remains unread and the suppressed notification is not replayed |
| User is using Buzz on a phone whose notifications are turned off, blocked by OS permissions, or silenced by Focus/Do Not Disturb | Still suppress alerts on the user's other devices in that community |
| A mobile installation disables push for an identity and community, or none has it enabled | Devices in use still send suppression activity signals for that identity and community |
| A relay does not advertise support for suppression, or has suppression turned off | Send no suppression activity signals to that relay; every device alerts as it would without suppression. A signal that reaches such a relay or relay node anyway is refused, and is neither stored nor delivered to any member; the client stops signaling on that connection (rule 22) |
| A relay with support refuses one signal for a passing reason, such as a rate limit or a fault | The client keeps signaling and sends its next renewal at the usual time (rule 22) |
| A client starts more sessions for one person in one community than the relay allows | The relay refuses the extra session, which suppresses nothing; the client keeps signaling, and the session starts once another has ended (rule 10) |
| User views one channel; a DM arrives elsewhere in the same connected community | The DM need not be visible for its mobile push notification to be suppressed |
| Desktop loses its connection to one community while the user stays active | Stop suppression for that community when the session's last renewal runs out, at most 30 seconds later, unless the desktop reconnects first; do not invalidate other connected communities solely because of that failure |
| User reaches five minutes of inactivity on a desktop, or two minutes on a phone or tablet | Resume pushes for new eligible messages without an additional delay |
| Unread messages were suppressed before the user became inactive | Keep their unread state; do not replay their mobile push notifications, and do not show them when a later push wakes the phone or tablet (rule 19) |
| A phone or tablet runs an app that does not limit what it shows to the messages it was sent a push for | Withhold no pushes from that installation; send it every push as without suppression (rule 19) |
| Observing computer-wide input would require new permission | Do not request it; use in-app activity within the last five minutes |
| Buzz loses focus on a desktop after recent in-app activity | Losing focus alone does not end suppression; the five-minute activity window still applies |
| Activity or connection status is uncertain | Favor sending the otherwise eligible mobile push |
| The only eligible desktop locks, sleeps, or quits Buzz | End suppression as soon as the relay receives the desktop's signal ending its session, regardless of recent activity; if that signal does not arrive, within 30 seconds of the session's last renewal |
| One desktop locks while another remains active and connected to the community | Continue suppression based on the other desktop |
| User is using Buzz on a phone, unlocked and in the foreground | Suppress alerts on the user's other devices in that community: withhold otherwise eligible mobile push notifications to other phones and tablets, and desktops skip their own banners and sounds (rule 1); the phone's own session never suppresses its own push |
| Buzz on that phone goes to the background, or the phone locks | End that phone's suppression the same way, regardless of recent touches |
| User switches community on a phone, removes a community, or signs out | End that device's session in each community it leaves, as soon as the relay receives the device's signal; if that signal does not arrive, within 30 seconds of the session's last renewal |
| Two of the user's devices are in use at once | Each suppresses the user's other devices and neither suppresses itself; a desktop with input in the last minute still shows its own banners and plays their sounds |
| User leaves a computer unlocked; a message arrives within five minutes of the last input | Suppress its mobile push notification and do not replay it. The second milestone will hold that push and send it once the desktop is no longer in use |
| User views one community on a desktop while other communities remain connected | Suppress mobile push notifications across all those connected communities |
| User uses Buzz on a phone, which connects only to its selected community | Suppress the user's other devices in that community only |
| The only qualifying desktop crashes or loses connectivity without warning | Expire its eligibility within 30 seconds of its last reliable confirmation; resume pushes for newly arriving eligible messages |
| User turns notifications off while offline, or the relay rejects the change | Immediately show that disabling was not confirmed and notifications may continue; retain the previously confirmed value and do not queue the change |
| Disable attempt times out, whether or not the relay committed the change | Show the same warning after at most approximately ten seconds, restore the previously confirmed value, and do not retry automatically |
| App restarts or reconnects after an unconfirmed preference change | Do not resubmit the failed attempt; show the relay's actual value on successful sync, without overwriting it with cached state |

## Deferred product questions and remaining design work

- **Logout:** signing out ends the device's sessions under rule 14. Still to define: whether signing out changes the device's identifier, which rule 10 otherwise keeps for as long as the app stays installed, and what happens to its push lease.
- **Multiple sessions:** define how contradictory or stale evidence about an individual session is handled; eligibility across sessions follows rule 10.
- **A device in use that cannot alert:** in the first milestone a device in use suppresses the user's other devices whatever its own notification permissions, alert settings, or Focus/Do Not Disturb mode (rule 7), so the user may get no banner, sound, or push on any device. Revisit this after feedback.
- **Alerts in the mobile app while it is in the foreground:** a phone or tablet in use suppresses the user's other devices (rule 1). The mobile app today shows no banner and plays no sound for a message that arrives while it is in the foreground, so a message outside the conversation on screen may alert on no device, even with every notification setting on. How the mobile app alerts in the foreground is outside this spec and is follow-up work. This spec puts no requirement on the mobile app for it and does not limit what a phone's or tablet's session suppresses.
- **Timing races:** define the decision point for a newly arriving message and ordering against concurrent suppression updates. Queued pushes are rechecked and discarded when suppressed (rule 21); pushes already sent by the relay are not recalled (rule 20).
- **Failure handling:** the stale-suppression bound is 30 seconds under rule 15, rule 8 settles a lost connection and a reconnect within that bound, and rule 14 settles how a known transition reaches the relay; define reliable confirmation, the detection bounds for those transitions, and how long a device waits for the relay to accept its signal before an intentional disconnect.
- **Identity and isolation:** define scope across identities, communities, relays, and installations. Connected communities need not be selected in the UI to qualify under rule 11.
- **Privacy:** define the minimum contents of suppression activity signals. Recipients and visibility are settled by rule 23; retention is settled by rule 24. Suppression must not imply read receipts. Rule 22 does not require a device to learn whether any mobile installation has push enabled.
- **Desktop alerts:** define what the relay tells a desktop about the user's other devices, so that it can skip its own banners and sounds under rule 1.
- **Second milestone:** state the requirements for holding a suppressed push; rules 13, 19, and 21 note where they will differ. They include how a renewal states how long its device counts as in use after an input, and the five-minute cap the relay puts on that time because it does not know the kind of device.

## Research context, not additional requirements

[Slack's notification documentation](https://slack.com/help/articles/201355156-Configure-your-Slack-notifications) describes default delivery after one minute of screen lock or ten minutes without cursor activity, and separately offers immediate delivery, delivery upon inactivity, or additional delay. This spec uses delivery upon inactivity with a five-minute inactivity threshold on a desktop. Five minutes halves how long alerts can be missed after walking away, and someone at the desk will touch the mouse or keyboard within that time.

The public documentation does not fully specify OS-wide versus app-focused activity detection, browser equivalence, arbitration among multiple devices, or queue behavior. Those details must not be represented as verified Slack behavior. Keyboard activity was discussed for Buzz, but Slack's cited text specifically names cursor activity.

## Architecture status

The relay is the selected suppression authority; the push gateway is outside suppression entirely. Short-lived renewals are the design direction, subject to the timing trade-offs below. Sessions are held in the memory of the relay's nodes and copied between them; they are not written to disk. Each signal is a signed event, and rule 8 says on which connection and from whom the relay accepts one. A signal's kind is taken from the range 40000–49999, so that a relay without support refuses it, and a relay with support never stores or delivers it (rule 22). The exact kind number, the encoding of a signal, whether a signal also states its community for the relay to confirm, how the relay tells the order in which a device sent its signals, the sizes of the limits in rules 10 and 22, and how a relay advertises support remain unresolved; they belong to the wire contract for suppression activity signals, a separate document that is not yet written. So do how a phone or tablet asks the relay which messages it sent a push for, and how the relay learns that an installation's app shows only those (rule 19). This document does not describe current implementation behavior, except where it says so.

### Short-lived suppression renewals

A device computes the remaining time until its [inactivity cutoff](../CONTEXT.md#inactivity-cutoff): five minutes after the last observed activity on a desktop, two minutes after the last touch on a phone or tablet (rule 13). A proposed renewal's validity is the lesser of 30 seconds and that remaining time. No input details are transmitted. The relay may still infer approximate activity from the timing and contents of suppression activity signals.

The cadence is a renewal every ten seconds, beginning as soon as the session qualifies. This leaves room for delay or a missed renewal before the 30-second expiry. Once the relay's confirmed expiry reaches the inactivity cutoff, further renewals that do not extend it can be omitted unless new activity occurs. Confirmation, lost renewals, ordering, and timing mechanics remain to be designed; merely sending a signal does not prove the relay received it.

The following example assumes instant delivery and successful receipt. The device is a desktop. Last activity is at 12:00, making the inactivity cutoff 12:05. The example isolates renewal timing; the session otherwise qualifies.

```mermaid
sequenceDiagram
    participant D as Desktop
    participant R as Relay

    Note over D: 12:00: user activity
    D->>R: 12:00:00: suppress for 30s
    Note over R: Expires at 12:00:30
    D->>R: 12:00:10: suppress for 30s
    Note over R: Expires at 12:00:40
    D->>R: 12:00:20: suppress for 30s
    Note over R: Expires at 12:00:50

    Note over D,R: Renewals continue every 10s
    D->>R: 12:04:20: suppress for 30s
    Note over R: Expires at 12:04:50
    D->>R: 12:04:30: suppress for 30s
    Note over R: Expires at 12:05:00

    Note over D: After confirmed receipt, no further renewals needed<br/>unless new user activity occurs
    Note over R: 12:05: suppression expires
```

If the device crashes, renewals stop and the last expiry stands. Starting a relative validity duration upon receipt would extend suppression by transit delay. The maximum five-second tolerance at the inactivity cutoff and separate 30-second stale-session bound still apply. Protection against delayed or stale renewals remains to be designed; this diagram is not a complete wire protocol.

Ending a session on a known lock, sleep, quit, move to the background, or intentional disconnect still applies (rule 14). Renewal expiry handles a lost connection (rule 8), an end signal that does not arrive (rule 14), and failures that cannot be reported. Renewals are sent whether or not any mobile installation has push enabled (rule 22).

### Activity authority and visible presence

The relay enforces suppression without gateway involvement. Appearing offline must not prevent suppression (rule 12). Signals go only to the relay, without broadcast to other members. Cooperating relays retain no activity history; every device in use signals, whether or not any mobile installation has push enabled (rule 22).

These choices have separate dimensions: local activity detection, the service that enforces suppression, and the status disclosed to other members. Sharing local detection does not require sharing public status, storage, or recipients.

**Rationale for separate events:** suppression renews every ten seconds and must expire within 30 seconds of the last reliable confirmation. Existing visible presence uses a 60-second heartbeat and a 180-second expiry. Combining them would couple different timing and disclosure rules and require additional handling when public presence is manually offline. Separate events preserve suppression's timing and keep its signals private to the relay without changing public presence. Local activity detection can still be shared.

Repository observations during discovery (not desired-behavior requirements):

- Desktop presence (`src/features/presence/hooks.ts` in the legacy desktop app, since removed from this repository; the desktop app lives in [block/buzz-app](https://github.com/block/buzz-app)) derives automatic activity separately from manual away/offline preferences. It uses OS idle information when available and in-app activity otherwise.
- Presence timing (`src/features/presence/lib/presence.ts` in the same app) already uses a ten-minute idle threshold, but a 60-second public-presence heartbeat.
- [Relay presence storage](../crates/buzz-pubsub/src/presence.rs) is scoped by community and user, with a 180-second expiry. That existing state alone does not satisfy the 30-second, per-device-session suppression requirement.
- [Push matching](../crates/buzz-relay/src/push_runtime.rs) currently happens at the relay, where event, user, community, and installation information meet.
- [Gateway delivery requests](../crates/buzz-push-gateway/src/model.rs) carry an opaque grant, request identifier, and expiry, with no event payload. Gateway [authority](../crates/buzz-push-gateway/src/authority.rs) binds installations to relay delegations rather than maintaining desktop activity state.

Relay enforcement fits existing community-scoped push matching and client connection boundaries. It assumes relay cooperation. User recourse for relay push abuse is separate work.

A suppression activity signal could convey only that a device qualifies for suppression in a particular community until a short expiry, instead of conveying raw input events or an exact last-interaction timestamp. Such a signal still reveals activity-related information to the relay. Private handling by a cooperative relay would not guarantee confidentiality against a malicious relay operator.

Public presence and suppression answer different product questions. A user may choose to appear away/offline while still using a device; a client may make them visibly online while its device is not in use. Appearing offline does not prevent suppression (rule 12). Manual away behavior remains unresolved. Reusing the same raw detector is a separate implementation option.
