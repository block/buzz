part of 'read_state_manager.dart';

/// A publication refused because the account's read state is full.
const readStateFullMessage =
    'Read state is full, so recent reads aren’t syncing to your other '
    'devices.';

/// Timestamp reservation and the shared full-snapshot capacity check.
extension ReadStateCapacity on ReadStateManager {
  /// Reserves the next timestamp. `created_at` is uint32 on the wire, so a
  /// reservation past it fails rather than wrapping or reusing one.
  int _reserve() {
    final next = max(max(_now(), _maxFetchedCreatedAt + 1), _lastReserved + 1);
    if (next > 4294967295) {
      throw StateError('No later read-state timestamp can be reserved');
    }
    return _lastReserved = next;
  }

  /// Folds a delta's events into the capacity basis, replacing each
  /// coordinate it carries. A delta shows no deletion, so the basis can only
  /// overcount until the next complete read.
  void _foldIntoCapacitySnapshot(List<NostrEvent> events) {
    _capacityIncludesDelta = true;
    if (events.isEmpty) return;
    final folded = {
      for (final event in _capacitySnapshot) _coordinate(event): event,
    };
    for (final event in events) {
      folded[_coordinate(event)] = event;
    }
    _capacitySnapshot = List.unmodifiable(folded.values);
  }

  String _coordinate(NostrEvent event) =>
      '${event.kind}:${event.pubkey}:${event.tags.where((tag) => tag.length >= 2 && tag.first == 'd').map((tag) => tag[1]).firstOrNull ?? ''}';

  void _checkSnapshotCapacity(
    List<NostrEvent> snapshot,
    Iterable<NostrEvent> writes,
  ) {
    final projected = {for (final event in snapshot) _coordinate(event): event};
    for (final event in writes) {
      projected[_coordinate(event)] = event;
      if (projected.length > readStateSnapshotMaxEvents ||
          utf8
                  .encode(
                    jsonEncode(
                      projected.values.map((event) => event.toJson()).toList(),
                    ),
                  )
                  .length >
              readStateSnapshotMaxBytes) {
        throw StateError(readStateFullMessage);
      }
    }
  }
}
