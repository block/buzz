part of 'relay_session.dart';

extension WorkspaceRelay on RelaySessionNotifier {
  Future<void> publishWorkspace({
    required String content,
    required int createdAt,
    required bool Function() active,
  }) async {
    final config = _snapshotConfig;
    if (!active() || _disposed || _ageRestricted) {
      throw StateError('Workspace change expired.');
    }
    final headers = await _snapshotAuth.headers(config, fresh: true);
    await submitSignedEventOnce(
      wsUrl: config.wsUrl,
      nsec: config.nsec!,
      headers: headers,
      kind: EventKind.readState,
      content: content,
      tags: const [
        ['d', 'channel-workspaces'],
        ['t', 'channel-workspaces'],
      ],
      createdAt: createdAt,
      socketFactory: _socketFactory,
      mayPublish: () =>
          active() &&
          !_disposed &&
          !_ageRestricted &&
          config.isSameCommunity(_snapshotConfig),
    );
  }
}
