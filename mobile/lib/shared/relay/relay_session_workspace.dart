part of 'relay_session.dart';

extension WorkspaceRelay on RelaySessionNotifier {
  Future<bool> supportsWorkspaceFiling() async {
    final config = _snapshotConfig;
    final response = await _httpQueryClient.sendBounded(
      http.Request('GET', Uri.parse(config.baseUrl).resolve('/'))
        ..headers['Accept'] = 'application/nostr+json',
      maxBytes: 64 * 1024,
      call: null,
      timeout: const Duration(seconds: 8),
      decorate: (client, active) => HostedRelayHttpClient(
        _snapshotAuth,
        config,
        inner: client,
        canSend: () =>
            active() &&
            !_disposed &&
            !_ageRestricted &&
            config.isSameCommunity(_snapshotConfig),
      ),
    );
    if (response.statusCode >= 500 || response.statusCode == 429) {
      throw StateError('Relay discovery is unavailable.');
    }
    if (response.statusCode != 200 ||
        _disposed ||
        !config.isSameCommunity(_snapshotConfig)) {
      return false;
    }
    final info = jsonDecode(
      relayResponseText(
        response.bodyBytes,
        response.headers['content-type'],
        maxInflatedBytes: 64 * 1024,
      ),
    );
    return info is Map &&
        info['supported_extensions'] is List &&
        (info['supported_extensions'] as List).contains(
          'buzz-workspace-cas-v1',
        );
  }

  Future<NostrEvent> publishWorkspace({
    required String content,
    required String revision,
    required String soloCoordinate,
    required String? teamRevision,
    required String? soloRevision,
    required int createdAt,
    required bool Function() active,
  }) async {
    final config = _snapshotConfig;
    if (!active() || _disposed || _ageRestricted) {
      throw StateError('Workspace change expired.');
    }
    final headers = await _snapshotAuth.headers(config, fresh: true);
    return submitSignedEventOnce(
      wsUrl: config.wsUrl,
      nsec: config.nsec!,
      headers: headers,
      kind: EventKind.readState,
      content: content,
      tags: [
        ['d', 'channel-workspaces'],
        ['t', 'channel-workspaces'],
        ['expected-revision', revision],
        ['expected-team', 'channel-sections', teamRevision ?? '-'],
        ['expected-solo', soloCoordinate, soloRevision ?? '-'],
      ],
      createdAt: createdAt,
      returnSignedEvent: true,
      socketFactory: _socketFactory,
      mayPublish: () =>
          active() &&
          !_disposed &&
          !_ageRestricted &&
          config.isSameCommunity(_snapshotConfig),
    );
  }
}
