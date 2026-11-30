part of 'channel_sections_manager.dart';

extension WorkspaceFilingSync on ChannelSectionsManager {
  Future<void> fileSoloChat(
    String channelId,
    String? target,
    MeGroups? solo,
  ) async {
    if (_filingChat) {
      throw StateError('Another workspace change is still saving. Try again.');
    }
    _filingChat = true;
    try {
      await _saveFiling(channelId, target, solo);
    } finally {
      _filingChat = false;
    }
  }

  Future<void> _saveFiling(
    String channelId,
    String? target,
    MeGroups? solo,
  ) async {
    final relay = _signedEventRelay;
    final session = _relaySession;
    bool active() => !_disposed && _remoteEnabled && _servesThisCommunity;
    if (!active() || relay == null || session == null) {
      throw StateError('Connect to your community to change workspaces.');
    }
    Future<NostrEvent> head() async {
      final events = await session.queryRelay([
        NostrFilter(
          kinds: const [EventKind.readState],
          authors: [pubkey],
          tags: const {
            '#d': [workspaceCoordinate],
          },
          limit: 1,
          extensions: const {'consistency': 'strong'},
        ),
      ]);
      final event = events.singleOrNull;
      if (!active() ||
          event == null ||
          event.getTagValue('d') != workspaceCoordinate ||
          !isAuthenticReadStateEvent(event, viewer: pubkey)) {
        throw StateError('Could not verify your saved workspaces.');
      }
      _mergeWorkspace(event);
      if (_workspaceEventId != event.id) {
        throw StateError('Workspaces changed. Try again.');
      }
      _onChanged();
      return event;
    }

    for (var attempt = 0; attempt < 3; attempt++) {
      final base = await head();
      WorkspaceLayout layout() => effectiveWorkspaceLayout(
        unified: _workspace,
        team: _confirmed,
        solo: solo,
      );
      if (layout().assignments[channelId] == target) return;
      final payload = workspaceFilingPayload(
        _crypto.decrypt(base.content),
        channelId,
        target,
        _confirmed,
        solo,
      );
      try {
        await relay.submit(
          kind: EventKind.readState,
          content: _crypto.encrypt(payload, maxBytes: 128 * 1024),
          tags: [
            ['d', workspaceCoordinate],
            ['t', workspaceCoordinate],
            ['expected-revision', base.id],
          ],
          createdAt: max(currentUnixSeconds(), base.createdAt + 1),
          mayPublish: () async => active(),
        );
      } on RelayEventRejectedException catch (error) {
        if (error.message == 'conflict: workspace revision changed') continue;
        rethrow;
      }
      await head();
      if (layout().assignments[channelId] != target) {
        throw StateError('Workspace change was not confirmed. Try again.');
      }
      return;
    }
    throw StateError('Workspaces are changing. Try the move again.');
  }
}
