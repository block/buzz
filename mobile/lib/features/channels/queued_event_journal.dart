import 'dart:async';
import '../../shared/relay/nostr_models.dart';

/// Persists the signed event before a queued send can reach the socket.
class QueuedEventJournal {
  QueuedEventJournal(this.event, this.persist);
  final NostrEvent? event;
  final Future<void> Function(NostrEvent) persist;

  static QueuedEventJournal? get current =>
      Zone.current[QueuedEventJournal] as QueuedEventJournal?;
  Future<void> run(Future<void> Function() send) =>
      runZoned(send, zoneValues: {QueuedEventJournal: this});
}

/// The relay can no longer take the saved event and a read doesn't show it.
/// It may still have been delivered and then deleted, so only the user can
/// decide to sign it again.
class QueuedDeliveryUnconfirmed implements Exception {}

/// The saved event no longer matches the message its queue would send now.
class QueuedEventChanged implements Exception {
  @override
  String toString() => 'Queued message recipients or content have changed.';
}
