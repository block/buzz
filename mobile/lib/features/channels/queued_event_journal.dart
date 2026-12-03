import 'dart:async';
import '../../shared/relay/nostr_models.dart';

/// Persists the signed event before a queued send can reach the socket.
class QueuedEventJournal {
  QueuedEventJournal(this.event, this.persist);
  final NostrEvent? event;
  final Future<void> Function(NostrEvent) persist;

  /// Set when the relay deleted the saved event: it was delivered, and the
  /// send settles without showing it.
  bool deleted = false;

  static QueuedEventJournal? get current =>
      Zone.current[QueuedEventJournal] as QueuedEventJournal?;
  Future<void> run(Future<void> Function() send) =>
      runZoned(send, zoneValues: {QueuedEventJournal: this});
}

/// The relay refused the saved event as expired and does not store it, so
/// only a new signature can deliver the message.
class QueuedDeliveryUnconfirmed implements Exception {}

/// The saved event no longer matches the message its queue would send now,
/// and the relay does not store it.
class QueuedEventChanged implements Exception {
  @override
  String toString() => 'Queued message recipients or content have changed.';
}
