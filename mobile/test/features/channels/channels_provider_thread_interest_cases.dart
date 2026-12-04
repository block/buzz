part of 'channels_provider_test.dart';

class _CountingPrefsStore extends InMemorySharedPreferencesStore {
  _CountingPrefsStore() : super.empty();

  final writesByKey = <String, int>{};

  @override
  Future<bool> setValue(String valueType, String key, Object value) {
    writesByKey.update(key, (n) => n + 1, ifAbsent: () => 1);
    return super.setValue(valueType, key, value);
  }
}

class _RootLookupRelay extends _FakeRelaySession {
  _RootLookupRelay(List<NostrEvent> messages)
    : super(
        recentMessages: messages,
        memberships: [_membership(_channelA, 'me')],
        metadata: [_meta(id: _channelA, name: 'general')],
      );
  int attempts = 0;
  int otherQueries = 0;
  bool fail = false;
  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filters.isNotEmpty &&
        filters.every(
          (f) => f.ids != null && f.authors?.contains('me') == true,
        )) {
      attempts++;
      if (fail) throw RelayException(503, '{"error":"query timed out"}');
      return [
        for (final id in filters.expand((f) => f.ids!))
          if (id.startsWith('a'))
            NostrEvent(
              id: id,
              pubkey: 'me',
              createdAt: 1,
              kind: 9,
              tags: const [
                ['h', _channelA],
              ],
              content: 'old root',
              sig: '',
            ),
      ];
    }
    otherQueries++;
    return super.queryRelay(filters, timeout: timeout);
  }
}

void _threadInterestCases() {
  for (final unavailable in ['connected', 'background', 'offline']) {
    _testWithClock(
      'root lookup retries the original replies after the unread cursor advances and remembers successful misses: $unavailable',
      (clock) {
        final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
        final events = [
          for (final prefix in ['a', 'b'])
            NostrEvent(
              id: 'reply-$prefix',
              pubkey: 'alice',
              createdAt: now,
              kind: 9,
              tags: [
                ['h', _channelA],
                ['e', prefix * 64, '', 'reply'],
              ],
              content: 'reply',
              sig: '',
            ),
        ];
        final relay = _RootLookupRelay(events)..fail = true;
        final container = _buildContainer(session: relay);
        addTearDown(container.dispose);
        container.read(channelsProvider);
        clock.flushMicrotasks();
        expect(relay.attempts, 1);
        final notifier = container.read(channelsProvider.notifier);
        if (unavailable == 'offline') {
          relay.setStatus(SessionStatus.disconnected);
        }
        if (unavailable == 'background') {
          (container.read(appLifecycleProvider.notifier)
                  as _FakeAppLifecycleNotifier)
              .pause();
        }
        relay.fail = false;
        relay.recentMessages = [];
        final previousQueries = relay.otherQueries;
        clock.elapse(const Duration(seconds: 10));
        if (unavailable != 'connected') {
          expect(relay.attempts, 1);
          return;
        }
        expect(relay.otherQueries, previousQueries);
        expect(relay.attempts, 2);
        expect(
          notifier
              .observedUnreadEventsByChannel[_channelA]?['reply-a']
              ?.activityEvent,
          isNotNull,
        );
        relay.recentMessages = events;
        unawaited(notifier.refresh());
        clock.flushMicrotasks();
        expect(relay.attempts, 2);
      },
    );
  }
  test('unread catch-up saves own thread interest once per batch', () async {
    const self = 'me';
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    String hexId(String prefix, int i) =>
        '$prefix${i.toRadixString(16).padLeft(63, '0')}';
    final replyRoots = [for (var i = 0; i < 40; i++) hexId('a', i)];
    final ownRoots = [for (var i = 0; i < 10; i++) hexId('b', i)];
    final session = _FakeRelaySession(
      memberships: [_membership(_channelA, self)],
      metadata: [_meta(id: _channelA, name: 'general')],
      recentMessages: [
        for (final (i, root) in replyRoots.indexed)
          NostrEvent(
            id: hexId('c', i),
            pubkey: self,
            createdAt: now - 600 + i,
            kind: 9,
            tags: [
              ['h', _channelA],
              ['e', root, '', 'root'],
              ['e', root, '', 'reply'],
            ],
            content: 'reply $i',
            sig: '',
          ),
        for (final (i, root) in ownRoots.indexed)
          NostrEvent(
            id: root,
            pubkey: self,
            createdAt: now - 300 + i,
            kind: 9,
            tags: const [
              ['h', _channelA],
            ],
            content: 'root $i',
            sig: '',
          ),
      ],
    );
    final store = _CountingPrefsStore();
    SharedPreferencesStorePlatform.instance = store;
    SharedPreferences.resetStatic();
    addTearDown(() {
      SharedPreferences.resetStatic();
      SharedPreferences.setMockInitialValues({});
    });
    final prefs = await SharedPreferences.getInstance();
    final container = _buildContainer(
      session: session,
      overrides: [savedPrefsProvider.overrideWithValue(prefs)],
    );
    addTearDown(container.dispose);

    await container.read(channelsProvider.future);
    await _settle();

    const participated = 'buzz-thread-participation.v1:me';
    const authored = 'buzz-thread-authored.v1:me';
    Set<String> saved(String key) => {
      ...(jsonDecode(prefs.getString(key)!) as List).cast<String>(),
    };
    expect(saved(participated), replyRoots.toSet());
    expect(saved(authored), ownRoots.toSet());
    expect(store.writesByKey['flutter.$participated'], 1);
    expect(store.writesByKey['flutter.$authored'], 1);
  });
}
