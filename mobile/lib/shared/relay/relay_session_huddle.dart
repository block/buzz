part of 'relay_session.dart';

extension RelayHuddleRequests on RelaySessionNotifier {
  /// Sends huddle commands even while the community's WebSocket is paused.
  Future<(http.Response, String)> requestHuddle(
    RelayConfig scope,
    String channelId,
    Map<String, Object> content,
  ) async {
    final generation = _contextGeneration;
    bool current() =>
        !_disposed &&
        !_ageRestricted &&
        generation == _contextGeneration &&
        scope.isSameCommunity(_currentConfig);
    if (!current()) throw StateError('Relay session is unavailable');
    final pubkey = ref.read(myPubkeyProvider);
    if (pubkey == null) throw StateError('Relay session has no signing key');

    final url = Uri.parse(
      scope.baseUrl,
    ).resolve('/').replace(pathSegments: ['huddle', channelId]);
    final body = utf8.encode(jsonEncode(content));
    final request = http.Request('POST', url)
      ..bodyBytes = body
      ..headers.addAll({
        'Content-Type': 'application/json',
        'Authorization': buildNip98AuthHeader(
          method: 'POST',
          url: url.toString(),
          bodyBytes: body,
          nsec: scope.nsec,
          pubkey: pubkey,
        ),
      });
    final response = await _httpQueryClient.sendBounded(
      request,
      maxBytes: 256 * 1024,
      timeout: const Duration(seconds: 8),
      call: null,
      decorate: (client, active) => HostedRelayHttpClient(
        ref.read(hostedRelayAuthProvider),
        scope,
        inner: client,
        canSend: () => active() && current(),
      ),
    );
    if (!current())
      throw StateError('Huddle request belongs to a retired session');
    return (response, pubkey);
  }
}
