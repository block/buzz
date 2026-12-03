part of 'read_state_manager.dart';

/// How long after a complete read the sync path may read deltas instead.
/// A delta proves nothing absent, so a peer's deleted follow coordinate is
/// noticed only by a complete read; this bounds how long that can wait.
const readStateCompleteReadInterval = Duration(hours: 1);

/// Reading the relay's stored read state into this manager.
extension _ReadStateSync on ReadStateManager {
  /// The cursor to read a delta from, or null for a complete read: none has
  /// merged yet, the newest is over [readStateCompleteReadInterval] old, or
  /// the clock moved backwards since.
  ReadStateCursor? get _deltaCursor {
    final at = _completeReadAt;
    if (at == null) return null;
    final age = _now() - at;
    return age >= 0 && age < readStateCompleteReadInterval.inSeconds
        ? _readCursor
        : null;
  }

  /// Reads and merges the stored read state. Soon after a complete read has
  /// merged, this reads only what the relay received since the newest merged
  /// read ([_deltaCursor]), so a resume with nothing new downloads almost
  /// nothing. A delta proves nothing absent, so only a complete read feeds
  /// follow absence; a delta's events are folded into the capacity basis,
  /// which a refusal confirms with a complete read. The publish path still
  /// reads complete snapshots for every decision that needs one.
  ///
  /// [complete] reads the full snapshot even when a delta would do.
  Future<bool> _fetchAndMerge({bool complete = false}) async {
    final read = ++_snapshotsStarted;
    final heads = Map.of(_followHeads);
    final after = complete ? null : _deltaCursor;
    var completeQuery = false;
    try {
      // Snapshot transport validates completeness and fences retired sessions.
      final fetched = await _relaySession!.fetchReadStateSnapshot(
        after: after,
        // Only the sync loop calls this, so a full query is its pass. The
        // transport reports one whatever chose it: a null cursor or a delta
        // the relay refused.
        onCompleteQuery: () {
          completeQuery = true;
          _markCompletePass();
        },
      );
      if (_disposed || !_servesThisCommunity) return false;
      final events = fetched.events;
      final newest = _settleSnapshot(read, succeeded: true);
      _mergeEvents(events);
      if (newest) {
        if (fetched.delta) {
          _foldIntoCapacitySnapshot(events);
        } else {
          _dropAbsentPeerFollows(heads, _capacitySnapshot = events);
          _capacityIncludesDelta = false;
          _completeBases++;
          _completeReadAt = _now();
        }
        _readCursor = fetched.cursor;
      }
      _followsLoaded = true;
      _applySeedBaseline();
      _retryRefusedReadingClears();
      await _persistLocalState();
      _followsRecovered = true;
      // Recheck after the save: a newer read may have failed meanwhile, and
      // its retry and error are its own.
      if (newest &&
          !_disposed &&
          _newestSettledSnapshot == read &&
          _lastSnapshotSucceeded) {
        // Hand outstanding marks to publication before the retry that would
        // have sent them is cancelled, and retire the read error this
        // success supersedes.
        if (_hasUnpublishedState()) _schedulePublish();
        _snapshotRetryAttempt = 0;
        _snapshotRetryTimer?.cancel();
        _snapshotRetryTimer = null;
        if (identical(syncError, _snapshotError)) syncError = null;
        _snapshotError = null;
      }
      _onChanged();
      return true;
    } catch (error) {
      // After a failed complete read the retry reads in full too, so a delta
      // that succeeds where this failed cannot reset its backoff. The
      // transport may read in full on its own (no delta offered, or after a
      // 400), so its report counts as well. A failed delta keeps the cursor.
      if (after == null || completeQuery) _readCursor = null;
      if (_settleSnapshot(read, succeeded: false)) {
        syncError = error;
        _snapshotError = error;
      }
      debugPrint('[ReadStateManager] snapshot failed: $error');
      _retrySnapshotUnlessPermanent(error);
      _onChanged();
      return false;
    }
  }

  /// Records snapshot read [read]'s outcome unless a newer read already
  /// settled. Returns whether it was recorded.
  bool _settleSnapshot(int read, {required bool succeeded}) {
    if (read < _newestSettledSnapshot) return false;
    _newestSettledSnapshot = read;
    _lastSnapshotSucceeded = succeeded;
    return true;
  }
}
