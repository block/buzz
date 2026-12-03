part of 'relay_session.dart';

// Kept beside its only users, since relay_session.dart is at its size limit.
final _liveEventObserverLists = Expando<List<void Function(NostrEvent)>>();

/// Observation of live deliveries, for work that must see every event the app
/// receives without owning a subscription.
extension RelaySessionLiveObservers on RelaySessionNotifier {
  /// Calls [observer] with every event this session delivers to a live
  /// subscription, once per subscription it matches, so the same event can
  /// arrive more than once. It runs before the subscriber, must return at
  /// once, and its throw is reported without costing the delivery. Returns
  /// the function that removes it.
  void Function() addLiveEventObserver(void Function(NostrEvent) observer) {
    final observers = _liveEventObservers..add(observer);
    return () => observers.remove(observer);
  }

  List<void Function(NostrEvent)> get _liveEventObservers =>
      _liveEventObserverLists[this] ??= [];
}

extension _RelaySessionDelivery on RelaySessionNotifier {
  void _scheduleFlush() {
    _flushTimer ??= Timer(
      const Duration(milliseconds: RelaySessionNotifier._eventBatchMs),
      _flushEventBuffer,
    );
  }

  void _flushBufferedEventsNow() {
    _flushTimer?.cancel();
    _flushTimer = null;
    _flushEventBuffer();
  }

  void _flushEventBuffer() {
    _flushTimer = null;
    if (_eventBuffer.isEmpty) return;

    final batch = List<_BufferedEvent>.from(_eventBuffer);
    _eventBuffer.clear();

    for (final buffered in batch) {
      final sub = _liveSubscriptions[buffered.subId];
      if (sub == null) continue;

      // Deduplicate per subscription. The same relay event can legitimately
      // match multiple live subscriptions, e.g. the channel list unread listener
      // and the open channel message listener.
      final deliveryKey = '${buffered.subId}:${buffered.event.id}';
      if (_recentDeliveryKeys.contains(deliveryKey)) continue;

      // Cap the dedup set to prevent unbounded memory growth.
      if (_recentDeliveryKeys.length >=
          RelaySessionNotifier._maxRecentDeliveryKeys) {
        _recentDeliveryKeys.clear();
      }
      _recentDeliveryKeys.add(deliveryKey);

      // Observers are not subscribers: one that throws costs neither the
      // subscriber nor the rest of the batch.
      if (_liveEventObservers.isNotEmpty) {
        for (final observer in List.of(_liveEventObservers)) {
          try {
            observer(buffered.event);
          } catch (error, stackTrace) {
            _diagnostics.reportError(
              error,
              stackTrace,
              operation: DiagnosticOperation.eventSubscriber,
            );
          }
        }
      }

      // A subscriber that throws must not cost the rest of the batch: its
      // delivery keys are already recorded, so lost events never come back.
      try {
        sub.onEvent(buffered.event);
      } catch (error, stackTrace) {
        _diagnostics.reportError(
          error,
          stackTrace,
          operation: DiagnosticOperation.eventSubscriber,
        );
      }
    }
  }

  void _reportInvalidRequest(String message) {
    if (!isInvalidRequestRejection(message)) return;
    _diagnostics.reportError(
      RelayInvalidRequest(),
      StackTrace.current,
      operation: DiagnosticOperation.relayRejection,
    );
  }
}
