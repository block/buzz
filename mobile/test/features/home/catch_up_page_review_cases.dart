part of 'catch_up_page_test.dart';

void _reviewRegressionTests() {
  testWidgets(
    'Opening a Home recap on the cover preserves the Messages selection',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(466, 678);
      tester.view.viewPadding = const FakeViewPadding(right: 76);
      tester.view.padding = const FakeViewPadding(right: 76);
      addTearDown(tester.view.reset);
      final pane = ConversationPaneController();
      addTearDown(pane.dispose);
      pane.open('previous', (_) => const Text('Previous conversation'));
      await _openHome(tester, pane: pane, inbox: const []);
      final row = find.text('Update in Walkthrough prep');
      await tester.scrollUntilVisible(
        row,
        260,
        scrollable: find.byType(Scrollable).first,
      );
      await Scrollable.ensureVisible(tester.element(row), alignment: .5);
      await tester.pumpAndSettle();
      await tester.tap(row);
      await tester.pumpAndSettle();
      expect(find.byType(ChannelDetailPage), findsOneWidget);
      await tester.binding.handlePopRoute();
      await tester.pumpAndSettle();
      expect(find.byType(CatchUpPage), findsOneWidget);
      expect(pane.selectedId, 'previous');
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );

  test('reaction history reads only newly mounted message IDs', () async {
    final relay = _ReactionRelay();
    final container = ProviderContainer(
      overrides: [
        myPubkeyProvider.overrideWithValue('reader'),
        relaySessionProvider.overrideWith(() => relay),
      ],
    );
    addTearDown(container.dispose);
    final targets = [
      for (var i = 0; i < 3; i++) (channelId: 'room', messageId: 'message-$i'),
    ];
    final mounted = [
      for (final t in targets.take(2))
        container.listen(catchUpReactionHistoryProvider(t), (_, _) {}),
    ];
    await Future.wait(
      targets
          .take(2)
          .map((t) => container.read(catchUpReactionHistoryProvider(t).future)),
    );
    expect(
      relay.queries.length,
      2,
    ); // Channel-scoped aux and unscoped deletions.
    expect(relay.queries.first.single.tags['#e'], ['message-0', 'message-1']);
    container.listen(catchUpReactionHistoryProvider(targets.last), (_, _) {});
    await container.read(catchUpReactionHistoryProvider(targets.last).future);
    for (final subscription in mounted) {
      subscription.close();
    }
    await container.pump();
    await container.read(catchUpReactionHistoryProvider(targets.first).future);
    relay.setStatus(SessionStatus.reconnecting);
    await container.pump();
    relay.setStatus(SessionStatus.connected);
    await container.pump();
    await container.read(catchUpReactionHistoryProvider(targets.last).future);
    expect(relay.queries.length, 4);
    expect(relay.queries.last.single.tags['#e'], ['message-2']);
  });
  test('offline parent waits for connection', () async {
    final relay = _ReactionRelay();
    final container = ProviderContainer(
      overrides: [
        myPubkeyProvider.overrideWithValue('me'),
        relaySessionProvider.overrideWith(() => relay),
      ],
    );
    addTearDown(container.dispose);
    container.read(relaySessionProvider);
    relay.setStatus(SessionStatus.disconnected);
    final provider = catchUpParentProvider((
      channelId: 'room',
      messageId: 'root',
    ));
    final sub = container.listen(provider, (_, _) {});
    relay.parentEvents.add(
      const NostrEvent(
        id: 'root',
        kind: 9,
        pubkey: 'a',
        createdAt: 1,
        tags: [
          ['h', 'room'],
        ],
        content: 'quoted',
        sig: '',
      ),
    );

    expect(await container.read(provider.future), isNull);
    expect(relay.parents, isEmpty);
    relay.setStatus(SessionStatus.connected);
    await container.read(provider.future);
    sub.close();
    await container.pump();
    relay.setStatus(SessionStatus.disconnected);
    await container.pump();
    expect((await container.read(provider.future))?.content, 'quoted');
    relay.setStatus(SessionStatus.connected);
    await container.pump();
    expect(relay.parents.single.ids, ['root']);
  });

  test(
    'a paused Home listener resumes with the current reactions after unrelated traffic',
    () async {
      final relay = _ReactionRelay();
      final container = ProviderContainer(
        overrides: [
          myPubkeyProvider.overrideWithValue('me'),
          relaySessionProvider.overrideWith(() => relay),
          homeAuxObserverProvider.overrideWithValue(relay.observe),
        ],
      );
      addTearDown(container.dispose);
      const target = (channelId: 'room', messageId: 'message');
      final provider = catchUpReactionsProvider(target);
      final subscription = container.listen(provider, (_, _) {});
      await container.read(catchUpReactionHistoryProvider(target).future);
      NostrEvent event(String id, String target, int kind) => NostrEvent(
        id: id,
        pubkey: 'alice',
        createdAt: 1,
        kind: kind,
        tags: [
          ['e', target],
        ],
        sig: '',
        content: '👍',
      );
      relay.deliver('room', event('old', 'message', EventKind.reaction));
      expect(subscription.read().single.emoji, '👍');
      subscription.pause();
      relay.deliver('room', event('delete', 'old', EventKind.deletion));
      for (var i = 0; i < 300; i++) {
        relay.deliver(
          'elsewhere',
          event('other-$i', 'other', EventKind.reaction),
        );
      }
      subscription.resume();
      await container.pump();
      expect(subscription.read(), isEmpty);
    },
  );

  testWidgets('20 unread channels of 50 messages build bounded previews', (
    tester,
  ) async {
    final relay = _ReactionRelay();
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    await tester.pumpWidget(
      ProviderScope(
        overrides: [
          savedPrefsProvider.overrideWithValue(prefs),
          relaySessionProvider.overrideWith(() => relay),
          myPubkeyProvider.overrideWithValue('reader'),
          channelsProvider.overrideWith(_BusyChannels.new),
          readStateProvider.overrideWith(_Reads.new),
          userCacheProvider.overrideWith(_Profiles.new),
          inboxItemsProvider.overrideWithValue(const []),
          observedInboxItemsProvider.overrideWithValue(const []),
          catchUpCountProvider.overrideWithValue(20),
          catchUpCountReadyProvider.overrideWithValue(true),
        ],
        child: MaterialApp(theme: AppTheme.light(), home: const CatchUpPage()),
      ),
    );
    await tester.pumpAndSettle();
    final container = ProviderScope.containerOf(
      tester.element(find.byType(CatchUpPage)),
      listen: false,
    );
    final entries = container.read(catchUpFeedProvider);
    expect(entries, hasLength(20));
    for (final entry in entries) {
      expect(entry.channelMessages, hasLength(3));
      expect(entry.marks, hasLength(50));
    }
    expect(
      find.byType(Card, skipOffstage: false).evaluate().length,
      lessThan(8),
    );
    final auxCalls = relay.queries
        .where((filters) => filters.any((f) => f.tags.containsKey('#e')))
        .length;
    expect(auxCalls, inInclusiveRange(1, 12));
  });

  testWidgets(
    'HomePage tab switches reuse both inventories and visible message bodies',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(390, 844));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      await _openHome(
        tester,
        page: HomePage(
          settingsPageBuilder: (_) => const SizedBox(),
          onAgents: (_) {},
          openBestieConversation: (_, _, _) async {},
        ),
      );
      const types = {
        '_FeedCard',
        '_ChannelRecap',
        '_CardMessage',
        '_ReactionBubble',
        'MessageContent',
        'ChannelsPage',
        '_ChannelTile',
      };
      final mounted = find
          .byWidgetPredicate(
            (widget) => types.contains(widget.runtimeType.toString()),
            skipOffstage: false,
          )
          .evaluate()
          .toList();
      expect(
        mounted.map((e) => e.widget.runtimeType.toString()).toSet(),
        types,
      );
      final rebuilt = <Element>{};
      final previous = debugOnRebuildDirtyWidget;
      debugOnRebuildDirtyWidget = (element, _) => rebuilt.add(element);
      try {
        for (final tab in [MobileTab.messages, MobileTab.home]) {
          tester
              .widget<MessagesNavigationBar>(find.byType(MessagesNavigationBar))
              .selectTab(tab);
          await tester.pumpAndSettle();
        }
      } finally {
        debugOnRebuildDirtyWidget = previous;
      }
      expect(
        mounted.where(rebuilt.contains).map((e) => e.widget.runtimeType),
        isEmpty,
      );
    },
  );
  testWidgets('an update in one channel rebuilds only its card', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(500, 4000));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    await _openHome(tester);
    final container = ProviderScope.containerOf(
      tester.element(find.byType(CatchUpPage)),
      listen: false,
    );
    final page = tester.element(find.byType(CatchUpPage));
    final changed = tester.element(
      find.byKey(const ValueKey(('card', 'source:Walkthrough prep'))),
    );
    final unchanged = tester.element(
      find.byKey(const ValueKey(('card', 'source:mobile'))),
    );
    final built = <Element>{};
    final previous = debugOnRebuildDirtyWidget;
    debugOnRebuildDirtyWidget = (element, _) => built.add(element);
    try {
      (container.read(channelsProvider.notifier) as _Channels).deliver(
        ObservedUnreadEvent(
          id: 'next',
          createdAt: 102,
          rootId: null,
          highPriority: false,
          countsTowardBadge: false,
          recapEvent: const NostrEvent(
            id: 'next',
            createdAt: 102,
            pubkey: 'another',
            kind: 9,
            tags: [
              ['h', 'Walkthrough prep'],
            ],
            content: 'Next message',
            sig: '',
          ),
        ),
      );
      await tester.pumpAndSettle();
    } finally {
      debugOnRebuildDirtyWidget = previous;
    }
    expect(built, contains(changed));
    expect(built, isNot(contains(unchanged)));
    expect(built, isNot(contains(page)));
  });
  testWidgets('a post arriving while Home is hidden waits for its return', (
    tester,
  ) async {
    await tester.binding.setSurfaceSize(const Size(500, 4000));
    addTearDown(() => tester.binding.setSurfaceSize(null));
    final shown = ValueNotifier(true);
    addTearDown(shown.dispose);
    await _openHome(
      tester,
      page: ValueListenableBuilder(
        valueListenable: shown,
        builder: (_, visible, _) => IndexedStack(
          index: visible ? 0 : 1,
          children: [
            CatchUpPage(visible: visible),
            const SizedBox(),
          ],
        ),
      ),
    );
    final container = ProviderScope.containerOf(
      tester.element(find.byType(CatchUpPage)),
      listen: false,
    );
    shown.value = false;
    await tester.pumpAndSettle();
    final home = find.descendant(
      of: find.byType(CatchUpPage, skipOffstage: false),
      matching: find.byWidgetPredicate((_) => true, skipOffstage: false),
    );
    final hidden = tester.elementList(home).toSet();
    final built = <Element>{};
    final previous = debugOnRebuildDirtyWidget;
    debugOnRebuildDirtyWidget = (element, _) => built.add(element);
    try {
      (container.read(channelsProvider.notifier) as _Channels).deliver(
        ObservedUnreadEvent(
          id: 'next',
          createdAt: 102,
          rootId: null,
          highPriority: false,
          countsTowardBadge: false,
          recapEvent: const NostrEvent(
            id: 'next',
            createdAt: 102,
            pubkey: 'another',
            kind: 9,
            tags: [
              ['h', 'Walkthrough prep'],
            ],
            content: 'Next message',
            sig: '',
          ),
        ),
      );
      await tester.pumpAndSettle();
    } finally {
      debugOnRebuildDirtyWidget = previous;
    }
    expect(built.intersection(hidden), isEmpty);
    expect(find.text('Next message', skipOffstage: false), findsNothing);
    shown.value = true;
    await tester.pumpAndSettle();
    expect(find.text('Next message'), findsOneWidget);
  });
  for (final (ready, complete) in [
    (true, true),
    (true, false),
    (false, false),
  ]) {
    testWidgets(
      'swiping a channel recap preserves its mention and thread reply (history ready: $ready, complete channel: $complete)',
      (tester) async {
        await tester.binding.setSurfaceSize(const Size(500, 1200));
        addTearDown(() => tester.binding.setSurfaceSize(null));
        await _openHome(tester, historyReady: ready, completeWindow: complete);
        final container = ProviderScope.containerOf(
          tester.element(find.byType(CatchUpPage)),
          listen: false,
        );
        final before = container.read(catchUpFeedProvider);
        expect(before.singleWhere((e) => e.id == 'source:mobile').marks.keys, [
          'mobile',
        ]);
        await tester.tap(find.text('1 unread channel'));
        await tester.pumpAndSettle();
        final card = find.byKey(const ValueKey('source:mobile'));
        await tester.drag(card, Offset(-tester.getSize(card).width * .8, 0));
        await tester.pumpAndSettle();
        final after = container
            .read(catchUpFeedProvider)
            .where((e) => e.channel.id == 'mobile');
        expect(
          after.map((e) => e.section),
          unorderedEquals(['Mentions', 'Thread replies']),
        );
        expect(container.read(readStateProvider).contexts, {
          (ready && complete ? 'activity:mobile' : 'msg:mobile'): 100,
        });
      },
    );
  }
  for (final at in [100, 101]) {
    testWidgets('a message arriving at $at during a swipe remains unread', (
      tester,
    ) async {
      await tester.binding.setSurfaceSize(const Size(500, 1200));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      await _openHome(tester);
      await tester.tap(find.text('1 Solo update'));
      await tester.pumpAndSettle();
      final card = find.byKey(const ValueKey('source:Walkthrough prep'));
      final container = ProviderScope.containerOf(
        tester.element(card),
        listen: false,
      );
      final drag = await tester.startGesture(tester.getCenter(card));
      await drag.moveBy(const Offset(-50, 0));
      await tester.pump();
      await drag.moveBy(const Offset(-65, 0));
      await tester.pump();
      final indicator = find.descendant(
        of: card,
        matching: find.byType(CircularProgressIndicator),
      );
      expect(
        tester.widget<CircularProgressIndicator>(indicator).value,
        greaterThan(0),
      );
      (container.read(channelsProvider.notifier) as _Channels).deliver(
        ObservedUnreadEvent(
          id: 'new',
          createdAt: at,
          rootId: null,
          highPriority: false,
          countsTowardBadge: false,
          recapEvent: NostrEvent(
            id: 'new',
            createdAt: at,
            pubkey: author,
            kind: 9,
            tags: const [
              ['h', 'Walkthrough prep'],
            ],
            content: 'Just arrived',
            sig: '',
          ),
        ),
      );
      await tester.pump();
      await drag.moveBy(Offset(-tester.getSize(card).width, 0));
      await tester.pump();
      expect(tester.widget<CircularProgressIndicator>(indicator).value, 1);
      await drag.up();
      await tester.pumpAndSettle();
      final entry = container
          .read(catchUpFeedProvider)
          .singleWhere((e) => e.id == 'source:Walkthrough prep');
      expect(entry.marks.keys, ['new']);
      final markers = container.read(readStateProvider).contexts;
      if (at > 100) expect(markers, {'activity:Walkthrough prep': 100});
    });
  }
  testWidgets('an incomplete empty load reports the gap', (tester) async {
    await tester.pumpWidget(
      ProviderScope(
        overrides: [
          myPubkeyProvider.overrideWithValue('reader'),
          catchUpFeedProvider.overrideWithValue(const []),
          catchUpCountProvider.overrideWithValue(0),
          catchUpCountReadyProvider.overrideWithValue(false),
          catchUpIncompleteProvider.overrideWithValue(true),
        ],
        child: MaterialApp(theme: AppTheme.light(), home: const CatchUpPage()),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.text('Some updates couldn’t be loaded.'), findsOneWidget);
    expect(find.text('You’re all caught up.'), findsNothing);
    expect(find.byKey(const ValueKey('Collecting your updates')), findsNothing);
  });
}

class _BusyChannels extends _Channels {
  @override
  List<String> get names => List.generate(20, (i) => 'room-$i');

  @override
  Map<String, Map<String, ObservedUnreadEvent>>
  get observedUnreadEventsByChannel => {
    for (final name in names)
      name: {
        for (var i = 0; i < 50; i++)
          '$name-$i': ObservedUnreadEvent(
            id: '$name-$i',
            createdAt: 100 + i,
            rootId: null,
            highPriority: false,
            countsTowardBadge: false,
            recapEvent: NostrEvent(
              id: '$name-$i',
              pubkey: author,
              createdAt: 100 + i,
              kind: 9,
              tags: [
                ['h', name],
              ],
              content: 'Message $i',
              sig: '',
            ),
          ),
      },
  };
}
