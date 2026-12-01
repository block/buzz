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

class QueuedDeliveryUnconfirmed implements Exception {}
