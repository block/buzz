part of 'relay_session.dart';

extension RelayHuddleRequests on RelaySessionNotifier {
  /// Sends a signed huddle command on this exact community's authenticated
  /// socket. Only a correlated, connection-local HUDDLE frame carries grants.
  Future<Map<String, dynamic>> requestHuddle(
    NostrEvent event,
    RelayConfig scope,
  ) async {
    bool matchesScope() =>
        !_disposed && !_ageRestricted && scope.isSameCommunity(_currentConfig);
    if (!matchesScope()) throw RelayNotConnectedError();

    final release = holdForBackgroundWork(const Duration(seconds: 18));
    try {
      if (!await connectForBackgroundWork(
            timeout: const Duration(seconds: 6),
          ) ||
          !matchesScope()) {
        throw RelayNotConnectedError();
      }
      final socket = _socket;
      if (!_socketConnected ||
          socket == null ||
          _connectedRelay != scope.baseUrl) {
        throw RelayNotConnectedError();
      }
      return await _huddleRequests.send(socket, event);
    } finally {
      release();
    }
  }
}

final class _HuddleRequests {
  final _pending = <String, Completer<Map<String, dynamic>>>{};

  Future<Map<String, dynamic>> send(
    RelaySocket socket,
    NostrEvent event,
  ) async {
    final completer = Completer<Map<String, dynamic>>();
    if (_pending.containsKey(event.id)) {
      throw StateError('Huddle request is pending.');
    }
    _pending[event.id] = completer;
    try {
      socket.send(['EVENT', event.toJson()]);
      return await completer.future.timeout(const Duration(seconds: 8));
    } finally {
      if (identical(_pending[event.id], completer)) _pending.remove(event.id);
    }
  }

  bool accept(List<dynamic> data) {
    switch (data) {
      case ['HUDDLE', final String requestId, final Map<String, dynamic> reply]:
        _pending.remove(requestId)?.complete(reply);
        return true;
      case ['OK', final String requestId, false, ...]:
        final pending = _pending.remove(requestId);
        if (pending == null) return false;
        pending.complete({'ok': false, 'code': 'denied'});
        return true;
      default:
        return false;
    }
  }

  void reject(Object? error) {
    for (final pending in _pending.values) {
      pending.completeError(RelayAckLostError(error));
    }
    _pending.clear();
  }
}
