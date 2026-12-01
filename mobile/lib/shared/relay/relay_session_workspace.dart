part of 'relay_session.dart';

final workspaceCapabilitiesProvider =
    NotifierProvider<WorkspaceCapabilities, Map<String, bool>>(
      WorkspaceCapabilities.new,
    );

class WorkspaceCapabilities extends Notifier<Map<String, bool>> {
  @override
  Map<String, bool> build() => {};

  void observe(String origin, dynamic info) {
    final extensions = info is Map ? info['supported_extensions'] : null;
    final supported =
        extensions is List && extensions.contains('buzz-workspace-cas-v1');
    if (state[origin] != supported) state = {...state, origin: supported};
  }
}

extension WorkspaceRelay on RelaySessionNotifier {
  Future<NostrEvent> publishWorkspace({
    required String content,
    required String revision,
    required String? soloCoordinate,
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
        if (soloCoordinate != null)
          ['expected-team', 'channel-sections', teamRevision ?? '-'],
        if (soloCoordinate != null)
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
