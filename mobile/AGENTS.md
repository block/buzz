# Mobile changes: read first

Follow the repository-wide [Mobile App (Flutter)](../AGENTS.md#mobile-app-flutter)
conventions and [REVIEWING.md](REVIEWING.md).

## Live-path performance rules

Changes that touch live relay delivery, timeline formatting, row caches, or
widgets mounted on active conversations must follow these four rules:

- **Per-flush, not per-event.** Batch live relay events inside the subscriber
  and publish derived state at most once per flush, never once per event.
- **`select` on broad providers.** Watch only the slice a widget or provider
  reads (for example `channelsProvider`, `relaySessionProvider`, or
  `channelMessagesProvider`) so unrelated fields do not trigger rebuilds.
- **Never republish unchanged state.** Compare before assigning notifier state
  or emitting lists/maps; keep object identity stable for untouched rows and
  `TimelineMessage` values.
- **New hot-path subscribers need a budget entry.** Any new subscriber on the
  live message, thread, or scroll paths must add a deterministic count-based
  assertion (no wall clock, no real timers) in
  `test/features/channels/channel_live_work_budget_journey_test.dart`.
