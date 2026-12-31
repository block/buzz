# Mobile push payload

Status: draft, not ready for implementation. This records a design exploration. Nobody has decided to build it.

Terminology is defined in [CONTEXT.md](../CONTEXT.md#notifications). This draft also uses four working terms that are not in the glossary yet:

- **Sealed payload**: bytes a relay attaches to a push, encrypted so that only the receiving installation can read them.
- **Sealed push**: a push that carries a sealed payload. A [wake signal](../CONTEXT.md#wake-signal) keeps its current meaning: the fixed push that carries nothing about any event.
- **Installation key**: the key that seals and opens the sealed payloads of one installation in one community.
- **Generic notification**: a notification that shows only fixed text, because the phone could not work out which message it was woken for or could not load it.

## Purpose

Today a relay asks the [push gateway](../CONTEXT.md#push-gateway) to send a wake signal that says nothing about the event behind it. The phone then queries its relays and has to work out which message the wake was for. When that query is slow, fails, or returns a different message than the one that caused the wake, the person sees a generic notification or the wrong message.

This design lets the push itself say which message it is for, and optionally carry what the notification should show, without telling the platform push services or the push gateway anything about the message. The goals are:

1. Fewer generic notifications.
2. A simpler and more effective way to repair a generic notification after it is shown.
3. Less network traffic for each push, and a shorter wait before the notification appears.

## Agreed requirements

### What a sealed payload carries

1. A relay may attach a sealed payload to a push. Everything the relay supplies travels inside it. Nothing relay-supplied travels in the clear: no event id, no community or relay identifier, no key identifier and no identifier assigned by the client.

2. A sealed payload always carries the id of the event it is for. What the notification should show is an optional part. That gives two forms of the same design:

   - **Identifier-only**: the payload names the event. The phone fetches that one event from that one relay and builds the notification from it.
   - **Content-included**: the payload also carries what to show, and the phone shows it without asking the relay for anything.

   The app handles both forms. The relay chooses the form for each push, so which form relays send first is not part of this design and can change without an app release.

3. In the content-included form the payload is a projection made by the relay, not the signed event. It carries the event id, the conversation the message is in, the sender's display name, a link to the sender's picture and the message text.

4. The phone does not check the author's signature before showing a content-included notification. A payload that opens with a community's installation key was sealed by that community's relay, and the phone trusts the relay for what the notification shows. The app verifies the real event as usual when the person opens the conversation.

5. The relay sends the raw message text, cut to fit the payload. The phone removes Markdown and makes the final cut for the [notification body](../CONTEXT.md#notification-body), as it does today ([ADR 0002](adr/0002-notification-message-text.md)). The rules for removing Markdown stay in one place, on the phone.

6. The relay includes a sender picture only when the sender's profile picture is an `http` or `https` link. A picture embedded in the profile as a `data:` URL is left out, and the notification then shows no sender picture.

7. A content-included notification is a snapshot of the message, the sender's name and the sender's picture at the time the relay sent the push. A later edit or deletion does not change or withdraw a notification that was already sent.

### Size

8. Every sealed payload has the same size, whatever it carries. The relay pads it to one constant, which starts at about 1 KB. The size of a push therefore says nothing about the length of the message or about which form was sent.

9. The relay sets the constant. The app opens a sealed payload of any size and discards the padding, with no check for an exact size. The push gateway enforces only an upper bound. The constant can then change with a relay update alone.

### Keys

10. Each installation creates a fresh random installation key for each community it is signed in to, and gives it to that community's relay inside its push lease. The key is not derived from the member's own key or from the key that encrypts the lease.

11. The installation key is a symmetric key held by the installation and the relay. There is no public and private pair. Sealing uses authenticated encryption, so a payload that opens is known to come from a holder of the key.

12. The presence of an installation key in a lease is what tells the relay that the installation can open sealed payloads. There is no separate flag.

13. Keys are never shared between communities. The phone finds the community a sealed push belongs to by trying each of its installation keys. The key that opens the payload identifies the community and shows that its relay sent the push. This keeps the property that two relays cannot link one installation across communities.

14. There is no scheduled key rotation. An installation key lasts as long as the sign-in it was created for and is sent again when the lease is renewed. Signing in again or reinstalling creates a new key. The old key stops being used when its lease is removed or expires.

### Showing the notification

15. A sealed push shows only its own message. The phone does not query for other messages it may have missed.

16. The relay's match against the push lease is final. The phone shows what arrives in a sealed push and does not match the message against its notification settings again. Checks that need nothing from the message stay on the phone, such as not notifying while the app is in the foreground or when notifications are turned off.

17. The relay sends at most one sealed push for an event to each lease. The phone keeps no record of the messages it has shown from sealed pushes. If a relay does send a second sealed push for the same event, the notification may appear twice.

18. A push that carries a sealed payload the phone cannot open, for example because no installation key opens it, shows a generic notification. The phone does not fall back to querying its relays for recent messages.

19. A generic notification keeps the sealed payload it arrived with and is repaired only from that payload, never from a query for recent messages. On Android the app can do this at any later time. On iOS it happens when a later push runs the notification service extension, if the extension is able to replace notifications that are already showing; otherwise the generic notification is cleared when the app is opened.

20. On Android the sealed payload is opened by the app's own Dart code in its background engine ([ADR 0006](adr/0006-android-notifications-run-app-dart-code.md)), with no separate native decryption. Sealed pushes on Android do not share a collapse key, so the platform push service keeps each one for a phone that is offline, up to its limit of 100.

### Transition and rollback

21. For a transition period the app handles both kinds of push, and decides for each push: one that carries a sealed payload takes the path in this document, and one that carries none is a wake signal and takes today's path.

22. Through the transition a relay advertises both the current push capability and a new one, and accepts both lease formats. It keeps rejecting lease members it does not know. The app writes an installation key into a lease only when the relay advertises the new capability, so an older relay never receives a lease it would reject.

23. Rolling back means the relay stops attaching sealed payloads and sends wake signals again. That is a relay-side switch. It needs no app release and no change to the advertised capabilities.

24. There is no fixed condition for ending the transition and removing today's path from the app.

### Measurement

25. Each time a push wakes the phone, the code that handles it saves a small record of the outcome: a notification with the message, or a generic notification and the reason. The app reports these records as counts the next time it is opened, through its [diagnostic reporting](../CONTEXT.md#diagnostic-reporting). Neither the relay nor the push gateway can see these outcomes, so the phone is the only place to count them. This measurement does not depend on the rest of the design and can be built before it.

## Behavioral examples

In these examples Ada is signed in to two communities on one phone.

| Situation | Result |
| --- | --- |
| A relay sends a content-included sealed push for a message from Grace in a channel. | The phone opens the payload with that community's installation key and shows Grace's name, picture and the message text without contacting the relay. |
| A relay sends an identifier-only sealed push. | The phone opens the payload, fetches that one event from that community's relay and shows it. |
| A relay that has not been updated, or one that has been rolled back, sends a wake signal. | The phone takes today's path and queries its relays. |
| A sealed push arrives after Ada reinstalled the app, sealed with the installation key of the old installation. | No key opens it. The phone shows a generic notification and does not query its relays. |
| The message is 4,000 characters long. | The relay cuts the text to fit the payload. The phone removes Markdown and cuts again to the notification body's length. |
| Grace's profile picture is embedded in her profile as a `data:` URL. | The payload carries no picture, and the notification shows none. |
| Grace edits or deletes the message after the relay sent the push. | The notification keeps showing the original text. |
| Ada's phone was offline while three sealed pushes were sent. | On Android the three arrive when the phone reconnects, and each shows its own message. On iOS the platform push service keeps only the most recent push for an offline phone, as it does today, so one notification appears. |
| A relay sends two sealed pushes for the same event. | The notification may appear twice. |
| A sealed push is delayed. Ada has already read the message in the app and left the app when it arrives. | The notification appears anyway. |

## Accepted consequences

- The content-included form reverses a rule of the current push design: that a relay supplies no bytes to the push, and that no event content passes through the platform push services. Message content passes through them, encrypted so that they cannot read it. They learn that a push happened and when, as they do today, and they see a payload of constant size.
- The phone trusts the relay for what a content-included notification shows, and for whether a message should notify at all. The mobile vision's principle not to trust relays still holds for everything the app shows inside itself, where events are verified. A relay that misuses pushes can already send unwanted wake signals today; with this design it could also put false text in a notification.
- A push that the platform push service holds for an offline phone can show a message that has since been edited, deleted or made inaccessible to the person.
- Text that is cut by the relay is vouched for by the relay, not by the sender's signature.
- With a payload of about 1 KB, text with heavy markup or in scripts that take several bytes per character shows less in the notification than it does today.
- Each push is larger than a wake signal. The phone is expected to use much less network traffic overall, because it no longer opens connections and queries every community for each push. This has not been measured.
- Because the phone keeps no record of what sealed pushes have shown, a duplicate sealed push shows twice, and a delayed push can notify for a message already read in the open app.
- After a rollback to wake signals, today's path on Android may once show again recent messages that sealed pushes had already shown, because its own record of shown messages does not include them.

## Deferred product questions and remaining design work

- Which form relays send first. Identifier-only removes the wrong-message guesses but still depends on a fetch succeeding in the time the platform allows. Content-included removes the fetch as well. The missing fact is how today's generic notifications divide between the two causes, which the measurement in requirement 25 would show.
- Edits and deletions. A later version could send a push that replaces or withdraws a notification. On iOS every push that runs the notification service extension shows a notification, so a deletion would likely show replacement text.
- End-to-end encrypted direct messages. A relay cannot read such a message, so it cannot cut its text. Those messages would use the identifier-only form, or a short preview that the sender encrypts for the recipient and the relay forwards inside the sealed payload. The payload format must leave room for both.
- Whether the iOS notification service extension can replace a notification that is already showing, which decides how a generic notification is repaired on iOS (requirement 19). This needs a check on a device.
- How a generic notification is repaired in the identifier-only form, where the saved payload holds only the event id and the repair needs the fetch to be tried again.
- What the app does on Android when more than 100 pushes were held for an offline phone and the platform push service reports that it dropped some.
- Whether a relay operator can choose the identifier-only form, or no sealed payload at all, as deployment configuration.
- The exact format: the cipher and how the key is encoded in the lease, the layout and padding of the payload, the size constant and the room it leaves for text, the name of the new capability, the lease version and the upper bound the push gateway enforces.
- Whether the sealed path can be told apart from today's path in the measurement, and which reasons for a generic notification are worth counting.
- Glossary entries for the working terms above, the wording of "wake signal", and the decisions that deserve an ADR. These wait until the work is going ahead.

## Research context

- The platform push services limit a push to 4096 bytes on both platforms. A sealed payload of about 1 KB grows by a third when encoded as text for the push and still leaves most of that limit unused.
- A notification body is at most 256 UTF-16 units ([ADR 0002](adr/0002-notification-message-text.md)), far less than the push services allow, which is why a relay can always cut a message to fit.
- Apple's service keeps only the most recent push for a phone that is offline. Google's keeps up to 100 that do not share a collapse key and reports when it had to drop some.
- Trying a few dozen keys against a payload of this size takes far less time than starting the code that handles the push.

## Architecture status

This document does not describe current implementation behavior.

### Repository observations

- Today the relay's request to the push gateway carries only a delivery grant, a request id and an expiry, built in [`push_runtime.rs`](../crates/buzz-relay/src/push_runtime.rs). The gateway rejects any request member it does not know ([`model.rs`](../crates/buzz-push-gateway/src/model.rs), [`http.rs`](../crates/buzz-push-gateway/src/http.rs)), so a gateway has to accept sealed payloads before any relay sends one.
- The gateway writes the whole push itself: a constant body for Apple's service ([`model.rs`](../crates/buzz-push-gateway/src/model.rs), [`apns.rs`](../crates/buzz-push-gateway/src/apns.rs)) and a constant data message with one shared collapse key for Google's ([`fcm.rs`](../crates/buzz-push-gateway/src/fcm.rs)). With this design the gateway would place the relay's opaque bytes beside that constant and would stop collapsing sealed pushes.
- The relay must not learn an installation's platform ([ADR 0004](adr/0004-push-gateway-hides-device-platform.md)). It would hand the gateway the same opaque bytes for every platform, and the gateway would fit them into each platform's message.
- The relay already checks, when it delivers, that the lease is still active and that its author may still read the event, in [`push_runtime.rs`](../crates/buzz-relay/src/push_runtime.rs). A sealed payload would be built after that check. Its delivery queue holds at most one job for each event and endpoint ([`push_wake_outbox.sql`](../schema/tables/public/push_wake_outbox.sql)), which is the basis for requirement 17.
- The lease plaintext is parsed strictly, and a lease with an unknown member is rejected ([`push_lease.rs`](../crates/buzz-relay/src/handlers/push_lease.rs)). An installation key therefore needs a new lease format that the relay accepts next to the current one (requirement 22).
- [Buzz push notes](buzz-push.md) say that incompatible behavior that clients must distinguish gets a new capability version. Sealed payloads are such a change.
- [NIP-PL](nips/NIP-PL.md), which the push notes call background for the current contract, states the rules this design changes: the push is a fixed reconnect instruction with no relay-supplied bytes, no event content passes through the platform push services, the gateway rejects every request member that describes content, clients remove duplicates by event id after fetching, and the fixed wake means a lease never expands what its author can read.
- The mobile app's handling of wake signals, which this design would replace for sealed pushes, is in [block/buzz-mobile](https://github.com/block/buzz-mobile): the iOS notification service extension and the Android background engine. The iOS extension has no code today for the kind of encryption a sealed payload needs. The fetch of a single event by id, needed for the identifier-only form, would reuse the extension's existing relay access.
- [Mobile diagnostic reporting](mobile-diagnostic-reporting.md) lists the iOS notification service extension as out of scope. The measurement in requirement 25 would report through the app, not from the extension, and would add one kind of count to that spec.
