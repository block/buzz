part of '../channel_detail_page_test.dart';

void bubbleLayoutTests() {
  messageAuthorVisibilityTests();
  for (final scale in [1.0, 2.0]) {
    testWidgets('narrated actions keep identity and replies at scale $scale', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(390, 1100);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final semantics = tester.ensureSemantics();
      final typing = _FakeTypingNotifier(const []);
      try {
        await tester.pumpWidget(
          _buildTestable(
            signingPubkey: 'self',
            textScaler: TextScaler.linear(scale),
            disableAnimations: true,
            typingNotifier: typing,
            inventoryAgents: const {'helper-one', 'helper-two'},
            channels: [_testChannel.copyWith(name: 'engineering')],
            users: const {
              'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              'self': UserProfile(
                pubkey: 'self',
                displayName: 'Alex *literal*',
              ),
            },
            messages: [
              _textMsg(id: 'before', pubkey: 'alice', content: 'Before'),
              _textMsg(
                id: threadIdRoot,
                pubkey: 'alice',
                content: 'Alice goes off to fix that bug right now',
                extraTags: [
                  ['treatment', 'action'],
                ],
              ),
              _reaction(id: 'root-action-reaction', targetId: threadIdRoot),
              _reaction(id: 'own-action-reaction', targetId: 'own-action'),
              _reaction(id: 'reply-action-reaction', targetId: threadIdR1),
              _textMsg(
                id: 'own-action',
                pubkey: 'self',
                content: r'Alex \*literal\* eats a drumstick',
                extraTags: [
                  ['treatment', 'action'],
                ],
              ),
              _textMsg(
                id: 'channel-action',
                pubkey: 'alice',
                content: 'Alice checks #engineering',
                extraTags: [
                  ['treatment', 'action'],
                ],
              ),
              _textMsg(id: 'after', pubkey: 'alice', content: 'After'),
              _textMsg(
                id: threadIdR1,
                pubkey: 'alice',
                content: 'Alice grabs a blowtorch',
                extraTags: [
                  ['treatment', 'action'],
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
              for (final pubkey in ['bob', 'casey'])
                _textMsg(
                  id: 'reply-$pubkey',
                  pubkey: pubkey,
                  content: 'Checking in',
                  extraTags: [
                    ['e', threadIdRoot, '', 'reply'],
                  ],
                ),
            ],
          ),
        );
        await tester.pumpAndSettle();
        typing.setEntries([
          for (final pubkey in ['helper-one', 'helper-two'])
            TypingEntry(
              pubkey: pubkey,
              threadHeadId: threadIdRoot,
              expiresAtMs: DateTime.now().millisecondsSinceEpoch + 60000,
            ),
        ]);
        await tester.pumpAndSettle();
        final summary = find.byKey(ValueKey('thread-summary-$threadIdRoot'));
        final replyLabel = find.descendant(
          of: summary,
          matching: find.text('3 replies'),
        );
        expect(replyLabel, findsOneWidget);
        final paragraph = tester.renderObject<RenderParagraph>(replyLabel);
        expect(paragraph.didExceedMaxLines, isFalse);
        expect(
          find.descendant(
            of: summary,
            matching: find.byKey(const ValueKey('thread-working-dots')),
          ),
          findsOneWidget,
        );
        expect(find.text('engineering'), findsOneWidget);
        expect(tester.takeException(), isNull);
        // Keep the remaining gesture journey focused on narration itself.
        typing.setEntries(const []);
        await tester.pumpAndSettle();
        Finder within(String id, Finder target) => find.descendant(
          of: find.byKey(ValueKey('message-row-$id')),
          matching: target,
        );
        expect(
          findRichText('Alice goes off to fix that bug right now'),
          findsOneWidget,
        );
        expect(findRichText('Alex *literal* eats a drumstick'), findsOneWidget);
        expect(
          within(threadIdRoot, find.byType(LocalSendBubbleSurface)),
          findsNothing,
        );
        expect(
          within('own-action', find.byType(LocalSendBubbleSurface)),
          findsNothing,
        );
        expect(
          within('after', find.byType(LocalSendBubbleSurface)),
          findsOneWidget,
        );
        expect(
          find.byKey(const ValueKey('message-author-after')),
          findsOneWidget,
        );
        final body = tester.widget<MessageContent>(
          within(threadIdRoot, find.byType(MessageContent)),
        );
        expect(body.baseStyle?.fontStyle, FontStyle.italic);
        void expectReactionBelowTimestamp(String rowKey) {
          final row = find.byKey(ValueKey(rowKey));
          final timestamp = find.descendant(
            of: row,
            matching: find.text(formatMessageTime(1000)),
          );
          final reactions = find.descendant(
            of: row,
            matching: find.byType(ReactionRow),
          );
          if (timestamp.evaluate().isNotEmpty) {
            expect(
              tester.getTopLeft(reactions).dy,
              greaterThanOrEqualTo(tester.getBottomLeft(timestamp).dy),
            );
          }
          final content = find.descendant(
            of: row,
            matching: find.byType(MessageContent),
          );
          expect(
            tester.getTopLeft(reactions).dx,
            closeTo(tester.getTopLeft(content).dx, 1),
          );
        }

        expectReactionBelowTimestamp('message-row-$threadIdRoot');
        expectReactionBelowTimestamp('message-row-own-action');
        expect(
          within(threadIdRoot, find.text(formatMessageTime(1000))),
          findsOneWidget,
        );
        expect(
          within('own-action', find.text(formatMessageTime(1000))),
          findsNothing,
        );
        expect(
          find.bySemanticsLabel('Open Alex *literal* profile'),
          findsOneWidget,
        );
        final profileControl = tester.getSemantics(
          find.bySemanticsLabel('Open Alex *literal* profile'),
        );
        expect(
          profileControl.getSemanticsData().hasAction(SemanticsAction.tap),
          isTrue,
        );
        profileControl.owner!.performAction(
          profileControl.id,
          SemanticsAction.tap,
        );
        await tester.pumpAndSettle();
        final profileSheet = find.byType(UserProfileSheet);
        expect(profileSheet, findsOneWidget);
        Navigator.of(tester.element(profileSheet)).pop();
        await tester.pumpAndSettle();
        expect(tester.takeException(), isNull);

        Future<void> expectActions(String text, {bool own = false}) async {
          await tester.ensureVisible(findRichText(text));
          await tester.pumpAndSettle();
          final target = findRichText(text).hitTestable();
          await tester.longPress(target);
          await tester.pumpAndSettle();
          expect(find.text('Copy text'), findsOneWidget);
          expect(find.text('Reply'), findsOneWidget);
          if (own) {
            expect(find.text('Edit message'), findsOneWidget);
            expect(find.text('Delete message'), findsOneWidget);
          }
          Navigator.of(tester.element(find.byType(BottomSheet))).pop();
          await tester.pumpAndSettle();
        }

        Future<void> swipeToReply(String text, String expectedRoot) async {
          await tester.ensureVisible(findRichText(text));
          await tester.pumpAndSettle();
          final drag = await tester.startGesture(
            tester.getCenter(findRichText(text).hitTestable()),
          );
          await drag.moveBy(const Offset(-25, 0));
          await drag.moveBy(const Offset(-150, 0));
          await tester.pump();
          expect(
            find.byKey(const ValueKey('swipe-reply-circle')),
            findsOneWidget,
          );
          await drag.up();
          await tester.pumpAndSettle();
          expect(
            tester
                .widget<ThreadDetailPage>(find.byType(ThreadDetailPage))
                .threadHead
                .id,
            expectedRoot,
          );
        }

        // At normal size this short action leaves unused space in its row.
        if (scale == 1) {
          final ownText = findRichText('Alex *literal* eats a drumstick');
          final ownRow = find.byKey(const ValueKey('message-row-own-action'));
          await tester.longPressAt(
            Offset(
              tester.getRect(ownRow).right - 2,
              tester.getRect(ownText).center.dy,
            ),
          );
          await tester.pumpAndSettle();
          expect(find.text('Copy text'), findsNothing);
        }
        await expectActions('Alex *literal* eats a drumstick', own: true);
        await expectActions('Alice goes off to fix that bug right now');
        await swipeToReply(
          'Alice goes off to fix that bug right now',
          threadIdRoot,
        );
        expect(findRichText('Alice grabs a blowtorch'), findsOneWidget);
        expectReactionBelowTimestamp('thread-message-row-$threadIdR1');
        expect(
          find.byKey(ValueKey('thread-message-row-$threadIdR1')),
          findsOneWidget,
        );
        await expectActions('Alice grabs a blowtorch');
        await swipeToReply('Alice grabs a blowtorch', threadIdR1);
        expect(tester.takeException(), isNull);
      } finally {
        semantics.dispose();
      }
    });
  }
  testWidgets('reply footer does not add reaction padding inside the bubble', (
    tester,
  ) async {
    await tester.pumpWidget(
      _buildTestable(
        messages: [
          _textMsg(id: 'plain', pubkey: 'alice', content: 'Same text'),
          _textMsg(id: threadIdRoot, pubkey: 'alice', content: 'Same text'),
          _textMsg(
            id: threadIdR1,
            pubkey: 'bob',
            content: 'Reply',
            extraTags: [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        ],
      ),
    );
    await tester.pumpAndSettle();
    Finder bubble(String id) => find
        .descendant(
          of: find.byKey(ValueKey('message-row-$id')),
          matching: find.byType(LocalSendBubbleSurface),
        )
        .first;
    expect(find.text('1 reply'), findsOneWidget);
    expect(
      tester.getSize(bubble(threadIdRoot)).height,
      closeTo(tester.getSize(bubble('plain')).height, 0.01),
    );
    expect(tester.takeException(), isNull);
  });

  for (final author in ['self', 'alice']) {
    testWidgets('date divider owns equal space around $author messages', (
      tester,
    ) async {
      tester.view.physicalSize = const Size(390, 1100);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      await tester.pumpWidget(
        _buildTestable(
          signingPubkey: 'self',
          messages: [
            _textMsg(
              id: 'before-day',
              pubkey: author,
              content: 'Before',
              createdAt: 1000,
            ),
            _textMsg(
              id: 'after-day',
              pubkey: author,
              content: 'After',
              createdAt: 87400,
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      final before = tester.getRect(
        find
            .descendant(
              of: find.byKey(const ValueKey('message-row-before-day')),
              matching: find.byType(LocalSendBubbleSurface),
            )
            .first,
      );
      final divider = tester.getRect(
        find.byKey(const ValueKey('channel-day-divider-opacity-87400')),
      );
      final after = tester.getRect(
        find.byKey(const ValueKey('message-author-after-day')),
      );
      expect(
        divider.top - before.bottom,
        closeTo(after.top - divider.bottom, 1),
      );
      expect(divider.top - before.bottom, closeTo(Grid.gutter, 1));
      expect(tester.takeException(), isNull);
    });
  }

  for (final personalChat in [false, true]) {
    for (final scale in [1.0, 2.0]) {
      testWidgets(
        'viewer bubbles align right: personal=$personalChat scale=$scale',
        (tester) async {
          tester.view.physicalSize = const Size(390, 1100);
          tester.view.devicePixelRatio = 1;
          addTearDown(tester.view.resetPhysicalSize);
          addTearDown(tester.view.resetDevicePixelRatio);
          await tester.pumpWidget(
            _buildTestable(
              signingPubkey: 'self',
              personalChat: personalChat,
              textScaler: TextScaler.linear(scale),
              users: const {
                'self': UserProfile(pubkey: 'self', displayName: 'Me'),
                'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
              },
              messages: [
                _textMsg(
                  id: 'incoming',
                  pubkey: 'alice',
                  content: 'Hello',
                  createdAt: 1000,
                ),
                _textMsg(
                  id: 'outgoing',
                  pubkey: 'self',
                  content: 'Hi',
                  createdAt: 1001,
                ),
                _reaction(
                  id: 'reaction-in',
                  targetId: 'incoming',
                  pubkey: 'self',
                ),
                _reaction(
                  id: 'reaction-out',
                  targetId: 'outgoing',
                  pubkey: 'alice',
                ),
              ],
            ),
          );
          await tester.pumpAndSettle();
          Rect bounds(String id, Finder child) => tester.getRect(
            find
                .descendant(
                  of: find.byKey(ValueKey('message-row-$id')),
                  matching: child,
                )
                .first,
          );
          final incoming = bounds(
            'incoming',
            find.byType(LocalSendBubbleSurface),
          );
          final outgoing = bounds(
            'outgoing',
            find.byType(LocalSendBubbleSurface),
          );
          expect(outgoing.center.dx, greaterThan(incoming.center.dx));
          expect(
            bounds(
              'outgoing',
              find.byKey(const ValueKey('message-author-outgoing')),
            ).right,
            lessThan(
              bounds(
                'outgoing',
                find.byKey(const ValueKey('message-timestamp-outgoing')),
              ).left,
            ),
          );
          expect(
            bounds(
              'incoming',
              find.byKey(const ValueKey('message-author-incoming')),
            ).right,
            lessThan(
              bounds(
                'incoming',
                find.byKey(const ValueKey('message-timestamp-incoming')),
              ).left,
            ),
          );

          expect(outgoing.right, greaterThan(300));
          expect(incoming.left, lessThan(90));
          final incomingAvatar = bounds(
            'incoming',
            find.byType(MessageMediaAvatar),
          );
          expect(incomingAvatar.right, lessThan(incoming.left));
          expect(incomingAvatar.size, const Size.square(36));
          expect(
            find.descendant(
              of: find.byKey(const ValueKey('message-row-outgoing')),
              matching: find.byType(MessageMediaAvatar),
            ),
            findsNothing,
          );
          expect(
            outgoing.right,
            closeTo(
              tester
                  .getRect(find.byKey(const ValueKey('message-row-outgoing')))
                  .right,
              0.01,
            ),
          );
          final incomingReaction = bounds(
            'incoming',
            find.byKey(const ValueKey('combined-reaction-tray')),
          );
          final outgoingReaction = bounds(
            'outgoing',
            find.byKey(const ValueKey('combined-reaction-tray')),
          );
          expect(
            outgoingReaction.center.dx,
            greaterThan(incomingReaction.center.dx),
          );
          expect(tester.takeException(), isNull);
        },
      );
    }
  }

  testWidgets('thread replies reclaim the outgoing avatar gutter', (
    tester,
  ) async {
    final root = _textMsg(id: threadIdRoot, pubkey: 'alice', content: 'Root');
    final reply = _textMsg(
      id: threadIdR1,
      pubkey: 'self',
      content: 'My reply',
      createdAt: 1100,
      extraTags: const [
        ['e', threadIdRoot, '', 'reply'],
      ],
    );
    await tester.pumpWidget(
      _buildTestable(
        signingPubkey: 'self',
        messages: [root, reply],
        threadReplies: {
          threadIdRoot: [reply],
        },
        initialThreadRootId: threadIdRoot,
      ),
    );
    await tester.pumpAndSettle();
    final row = find.byKey(const ValueKey('thread-message-row-$threadIdR1'));
    final bubble = tester.getRect(
      find
          .descendant(of: row, matching: find.byType(LocalSendBubbleSurface))
          .first,
    );
    expect(
      find.descendant(of: row, matching: find.byType(MessageMediaAvatar)),
      findsNothing,
    );
    expect(bubble.right, closeTo(tester.getRect(row).right, 0.01));
    expect(tester.takeException(), isNull);
  });

  testWidgets('large activity members build and fetch only visible rows', (
    tester,
  ) async {
    final loaded = <String>{};
    final cache = _FakeUserCacheNotifier(
      {},
      preload: (pubkeys) async {
        loaded.addAll(pubkeys);
        return true;
      },
    );
    await tester.pumpWidget(
      _buildTestable(
        messages: [
          for (var index = 0; index < 1000; index++)
            _systemMsg(
              id: 'bulk-${index.toString().padLeft(4, '0')}',
              payload: {
                'type': 'member_removed',
                'actor': 'alice',
                'target': 'target-$index',
              },
            ),
        ],
        userCacheNotifier: cache,
      ),
    );
    await tester.pumpAndSettle();
    loaded.clear();
    await tester.tap(find.text('See all'));
    await tester.pumpAndSettle();
    expect(
      find.byKey(const ValueKey('activity-member-target-999')),
      findsNothing,
    );
    expect(loaded.length, allOf(greaterThan(0), lessThan(20)));
    final list = find.byKey(const ValueKey('activity-members-list'));
    final scrollable = find.descendant(
      of: list,
      matching: find.byType(Scrollable),
    );
    await tester.scrollUntilVisible(
      find.byKey(const ValueKey('activity-member-target-50')),
      300,
      scrollable: scrollable,
    );
    await tester.pumpAndSettle();
    expect(loaded, contains('target-50'));
    expect(loaded.length, lessThan(100));
    final beforeUpdate = {...loaded};
    cache.replace(
      const UserProfile(pubkey: 'target-50', displayName: 'Updated target'),
    );
    await tester.pumpAndSettle();
    expect(find.text('Updated target'), findsOneWidget);
    expect(loaded, beforeUpdate);
    expect(tester.takeException(), isNull);
  });

  testWidgets('status bar pagination is capped and later taps continue', (
    tester,
  ) async {
    final notifier = _FakeMessagesNotifier(
      [
        for (var index = 0; index < 30; index++)
          _textMsg(
            id: 'recent-$index',
            pubkey: 'alice',
            content: 'Recent $index',
            createdAt: 3000 + index,
          ),
      ],
      olderPages: [
        for (var index = 1; index <= 10; index++)
          [
            _textMsg(
              id: 'page-$index',
              pubkey: 'alice',
              content: 'Older page $index',
              createdAt: 3000 - index * 100,
            ),
          ],
      ],
    );
    await tester.pumpWidget(
      _buildTestable(messages: const [], messagesNotifier: notifier),
    );
    await tester.pumpAndSettle();
    expect(notifier.fetchOlderCalls, 0);
    for (final expected in [3, 6, 9, 10]) {
      await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        'flutter/status_bar',
        const JSONMethodCodec().encodeMethodCall(
          const MethodCall('handleScrollToTop'),
        ),
        (_) {},
      );
      await tester.pumpAndSettle();
      expect(notifier.fetchOlderCalls, expected);
      expect(find.text('Older page $expected').hitTestable(), findsOneWidget);
      await tester.pumpAndSettle();
      expect(
        notifier.fetchOlderCalls,
        expected,
        reason: 'landing must not bypass the gesture cap',
      );
    }
    expect(notifier.reachedOldest, isTrue);
  }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

  testWidgets(
    'grouped removal quick reactions remove reactions on later events',
    (tester) async {
      final actions = _GroupedReactionActions();
      await tester.pumpWidget(
        _buildTestable(
          signingPubkey: 'self',
          messages: [
            for (var index = 0; index < 3; index++)
              _systemMsg(
                id: 'removal-$index',
                payload: {
                  'type': 'member_removed',
                  'actor': 'alice',
                  'target': 'target-$index',
                },
                createdAt: 1000 + index,
              ),
            for (var index = 1; index < 3; index++)
              _reaction(
                id: 'own-$index',
                targetId: 'removal-$index',
                pubkey: 'self',
              ),
          ],
          createChannelActions: (_) => actions,
        ),
      );
      await tester.pumpAndSettle();
      await tester.longPress(
        find.byKey(const ValueKey('system-message-row-removal-0')),
      );
      await tester.pumpAndSettle();
      final quick = find.byKey(const ValueKey('quick-reaction-👍'));
      expect(quick, findsOneWidget);
      expect(
        find.descendant(
          of: quick,
          matching: find.byWidgetPredicate(
            (widget) =>
                widget is Semantics && widget.properties.selected == true,
          ),
        ),
        findsOneWidget,
      );
      await tester.tap(quick);
      await tester.pumpAndSettle();
      expect(actions.removed, ['own-1', 'own-2']);
      expect(actions.added, isEmpty);
    },
  );

  testWidgets(
    'a failed grouped quick reaction still shows its notice after the row '
    'is rebuilt away',
    (tester) async {
      final removals = [
        for (var index = 0; index < 3; index++)
          _systemMsg(
            id: 'removal-$index',
            payload: {
              'type': 'member_removed',
              'actor': 'alice',
              'target': 'target-$index',
            },
            createdAt: 1000 + index,
          ),
      ];
      final notifier = _FakeMessagesNotifier(removals);
      final actions = _OfflineGroupedReactionActions();
      await tester.pumpWidget(
        _buildTestable(
          toastHost: true,
          signingPubkey: 'self',
          messages: const [],
          messagesNotifier: notifier,
          createChannelActions: (_) => actions,
        ),
      );
      await tester.pumpAndSettle();
      await tester.longPress(
        find.byKey(const ValueKey('system-message-row-removal-0')),
      );
      await tester.pumpAndSettle();

      // A new message shifts the timeline while the sheet is open.
      notifier.setMessages([
        _textMsg(
          id: 'newer',
          pubkey: 'alice',
          content: 'Newer',
          createdAt: 2000,
        ),
      ]);
      await tester.pump();
      expect(
        find.byKey(const ValueKey('system-message-row-removal-0')),
        findsNothing,
      );
      await tester.tap(find.byKey(const ValueKey('quick-reaction-👍')));
      await tester.pumpAndSettle();

      expect(actions.attempts, 1);
      expect(
        find.text('Couldn’t add reaction. No connection.'),
        findsOneWidget,
      );
      await tester.pumpAndSettle(const Duration(seconds: 10));
    },
  );

  testWidgets(
    'status bar navigation fetches short history and stops on failure',
    (tester) async {
      for (final fail in [false, true]) {
        final notifier = _FakeMessagesNotifier(
          [
            for (var index = 0; index < 30; index++)
              _textMsg(
                id: 'recent-$index',
                pubkey: 'alice',
                content: 'Recent $index',
                createdAt: 3000 + index,
              ),
          ],
          olderPages: [
            [
              _textMsg(
                id: 'middle',
                pubkey: 'alice',
                content: 'Middle page',
                createdAt: 2000,
              ),
            ],
            [
              _textMsg(
                id: 'oldest',
                pubkey: 'alice',
                content: 'First page',
                createdAt: 1000,
              ),
            ],
          ],
          failOlderFetch: fail,
        );
        await tester.pumpWidget(
          _buildTestable(messages: const [], messagesNotifier: notifier),
        );
        await tester.pumpAndSettle();
        expect(notifier.fetchOlderCalls, 0);
        await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
          'flutter/status_bar',
          const JSONMethodCodec().encodeMethodCall(
            const MethodCall('handleScrollToTop'),
          ),
          (_) {},
        );
        await tester.pumpAndSettle();
        expect(notifier.fetchOlderCalls, fail ? 1 : 2);
        if (!fail) {
          expect(find.text('First page').hitTestable(), findsOneWidget);
        }
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox());
      }
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );

  for (final thread in [false, true]) {
    for (final tagged in [false, true]) {
      testWidgets(
        'attachments isolate both group boundaries, thread=$thread tagged=$tagged',
        (tester) async {
          final events = [
            if (thread)
              _textMsg(
                id: threadIdRoot,
                pubkey: 'bob',
                content: 'Root',
                createdAt: 900,
              ),
            for (var index = 0; index < 3; index++)
              _textMsg(
                id: 'boundary-$index',
                pubkey: 'alice',
                createdAt: 1000 + index,
                content: index == 1
                    ? '![photo](https://example.com/photo.png)'
                    : 'Text $index',
                extraTags: [
                  if (thread) ['e', threadIdRoot, '', 'reply'],
                  if (tagged && index == 1)
                    [
                      'imeta',
                      'url https://example.com/photo.png',
                      'm image/png',
                    ],
                ],
              ),
          ];
          final messages = formatTimeline(events);
          await tester.pumpWidget(
            _buildTestable(
              messages: events,
              home: thread
                  ? ThreadDetailPage(
                      threadHead: messages.firstWhere(
                        (message) => message.id == threadIdRoot,
                      ),
                      allMessages: messages,
                      channelId: _channelId,
                      currentPubkey: 'me',
                      isMember: true,
                      isArchived: false,
                    )
                  : null,
            ),
          );
          await tester.pumpAndSettle();
          for (var index = 0; index < 3; index++) {
            if (thread) {
              final list = tester.widget<ScrollablePositionedList>(
                find.byKey(const ValueKey('thread-message-list')),
              );
              list.itemScrollController!.jumpTo(index: index + 1);
              await tester.pumpAndSettle();
            }
            final row = find.byKey(
              ValueKey(
                '${thread ? 'thread-message-row' : 'message-row'}-boundary-$index',
              ),
            );
            final content = tester.widget<MessageContent>(
              find.descendant(of: row, matching: find.byType(MessageContent)),
            );
            expect(content.bubbleStart, isTrue, reason: 'start $index');
            expect(content.bubbleEnd, isTrue, reason: 'end $index');
            expect(
              find.descendant(of: row, matching: find.byType(AvatarImage)),
              findsOneWidget,
            );
          }
        },
      );
    }
  }

  testWidgets(
    'legacy purpose activity is hidden without splitting the sender group',
    (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(
              id: 'before-purpose',
              pubkey: 'alice',
              content: 'Before',
              createdAt: 1000,
            ),
            _systemMsg(
              id: 'purpose-change',
              payload: {
                'type': 'purpose_changed',
                'actor': 'alice',
                'purpose': 'Legacy purpose',
              },
              createdAt: 1010,
            ),
            _reaction(id: 'purpose-reaction', targetId: 'purpose-change'),
            _textMsg(
              id: 'after-purpose',
              pubkey: 'alice',
              content: 'After',
              createdAt: 1020,
            ),
            _systemMsg(
              id: 'topic-change',
              payload: {
                'type': 'topic_changed',
                'actor': 'alice',
                'topic': 'Current topic',
              },
              createdAt: 1030,
            ),
          ],
          users: const {
            'alice': UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
        ),
      );
      await tester.pumpAndSettle();
      expect(
        find.byKey(const ValueKey('system-message-row-purpose-change')),
        findsNothing,
      );
      expect(findRichText('Legacy purpose'), findsNothing);
      expect(find.byType(ReactionRow), findsNothing);
      expect(
        find.byKey(const ValueKey('message-author-before-purpose')),
        findsOneWidget,
      );
      expect(
        find.byKey(const ValueKey('message-author-after-purpose')),
        findsNothing,
      );
      expect(
        findRichText('changed the topic to "Current topic"'),
        findsOneWidget,
      );
    },
  );

  testWidgets('single-line activity uses text without an icon', (tester) async {
    await tester.pumpWidget(
      _buildTestable(
        messages: [
          _systemMsg(
            id: 'single-line',
            payload: {'type': 'channel_archived', 'actor': 'alice'},
          ),
        ],
        users: {
          'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
        },
      ),
    );
    await tester.pumpAndSettle();
    final card = find.byKey(const ValueKey('activity-card-single-line'));
    final icon = find.descendant(of: card, matching: find.byType(Icon));
    expect(icon, findsNothing);
    expect(findRichText('archived this conversation'), findsOneWidget);
  });

  testWidgets(
    'keeps centered activities timestamp-free at accessibility text sizes',
    (tester) async {
      tester.view.physicalSize = const Size(240, 600);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.resetPhysicalSize);
      addTearDown(tester.view.resetDevicePixelRatio);

      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _systemMsg(
              id: 'sys-accessible',
              payload: {'type': 'channel_archived', 'actor': 'alice'},
              createdAt:
                  DateTime(2026, 7, 28, 12, 34).millisecondsSinceEpoch ~/ 1000,
            ),
          ],
          users: {
            'alice': const UserProfile(pubkey: 'alice', displayName: 'Alice'),
          },
          textScaler: const TextScaler.linear(3),
        ),
      );
      await tester.pumpAndSettle();

      final timestampFinder = find.byKey(
        const ValueKey('system-message-timestamp-alice'),
      );
      expect(timestampFinder, findsNothing);
      final card = find.byKey(const ValueKey('activity-card-sys-accessible'));
      final icon = find.descendant(of: card, matching: find.byType(Icon));
      expect(icon, findsNothing);
      expect(tester.takeException(), isNull);
    },
  );

  for (final thread in [false, true]) {
    testWidgets('status bar tap reaches oldest content, thread=$thread', (
      tester,
    ) async {
      final events = [
        _textMsg(
          id: threadIdTopDashRoot,
          pubkey: 'bob',
          content: 'Oldest content',
          createdAt: 900,
        ),
        for (var index = 0; index < 60; index++)
          _textMsg(
            id: 'top-$index',
            pubkey: 'alice',
            content: 'Message $index',
            createdAt: 1000 + index,
            extraTags: thread
                ? const [
                    ['e', threadIdTopDashRoot, '', 'reply'],
                  ]
                : const [],
          ),
      ];
      final messages = formatTimeline(events);
      await tester.pumpWidget(
        _buildTestable(
          messages: events,
          home: thread
              ? ThreadDetailPage(
                  threadHead: messages.firstWhere(
                    (m) => m.id == threadIdTopDashRoot,
                  ),
                  allMessages: messages,
                  channelId: _channelId,
                  currentPubkey: 'me',
                  isMember: true,
                  isArchived: false,
                )
              : null,
        ),
      );
      await tester.pumpAndSettle();
      final list = tester.widget<ScrollablePositionedList>(
        find.byKey(
          ValueKey(thread ? 'thread-message-list' : 'channel-message-list'),
        ),
      );
      list.itemScrollController!.jumpTo(index: thread ? 55 : 0);
      await tester.pumpAndSettle();
      expect(find.text('Oldest content').hitTestable(), findsNothing);
      await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
        'flutter/status_bar',
        const JSONMethodCodec().encodeMethodCall(
          const MethodCall('handleScrollToTop'),
        ),
        (_) {},
      );
      await tester.pumpAndSettle();
      expect(find.text('Oldest content').hitTestable(), findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
  }

  testWidgets('newest short message keeps the same group gap', (tester) async {
    await tester.pumpWidget(
      _buildTestable(
        messages: [
          for (var index = 0; index < 3; index++)
            _textMsg(
              id: 'gap-$index',
              pubkey: 'alice',
              content: 'Short',
              createdAt: 1000 + index,
            ),
        ],
      ),
    );
    await tester.pumpAndSettle();
    Rect bubble(int index) => tester.getRect(
      find.descendant(
        of: find.byKey(ValueKey('message-row-gap-$index')),
        matching: find.byKey(const ValueKey('message-text-bubble-0')),
      ),
    );
    final firstGap = bubble(1).top - bubble(0).bottom;
    final newestGap = bubble(2).top - bubble(1).bottom;
    expect(newestGap, closeTo(firstGap, 0.01));
  });

  testWidgets('newest short thread reply keeps the same group gap', (
    tester,
  ) async {
    final events = [
      _textMsg(
        id: threadIdRoot,
        pubkey: 'bob',
        content: 'Root',
        createdAt: 900,
      ),
      for (var index = 0; index < 3; index++)
        _textMsg(
          id: 'gap-$index',
          pubkey: 'alice',
          content: 'Short',
          createdAt: 1000 + index,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
    ];
    final messages = formatTimeline(events);
    await tester.pumpWidget(
      _buildTestable(
        messages: events,
        home: ThreadDetailPage(
          threadHead: messages.firstWhere((m) => m.id == threadIdRoot),
          allMessages: messages,
          channelId: _channelId,
          currentPubkey: 'me',
          isMember: true,
          isArchived: false,
        ),
      ),
    );
    await tester.pumpAndSettle();
    Rect bubble(int index) => tester.getRect(
      find.descendant(
        of: find.byKey(ValueKey('thread-message-row-gap-$index')),
        matching: find.byKey(const ValueKey('message-text-bubble-0')),
      ),
    );
    expect(
      bubble(2).top - bubble(1).bottom,
      closeTo(bubble(1).top - bubble(0).bottom, 0.01),
    );
  });

  testWidgets('channel groups keep one avatar on the last message', (
    tester,
  ) async {
    final notifier = _FakeMessagesNotifier([
      _textMsg(id: 'first', pubkey: 'alice', content: 'First'),
      _textMsg(id: 'last', pubkey: 'alice', content: 'Last', createdAt: 1010),
    ]);
    await tester.pumpWidget(
      _buildTestable(messages: const [], messagesNotifier: notifier),
    );
    await tester.pumpAndSettle();
    final first = find.byKey(const ValueKey('message-row-first'));
    final last = find.byKey(const ValueKey('message-row-last'));
    expect(
      find.descendant(of: first, matching: find.byType(AvatarImage)),
      findsNothing,
    );
    expect(
      find.descendant(of: last, matching: find.byType(AvatarImage)),
      findsOneWidget,
    );
    expect(find.byKey(const ValueKey('message-author-first')), findsOneWidget);
    expect(find.byKey(const ValueKey('message-author-last')), findsNothing);
    expect(
      find.byWidgetPredicate(
        (widget) =>
            widget.key is ValueKey<String> &&
            (widget.key! as ValueKey<String>).value.startsWith(
              'message-text-bubble-',
            ),
      ),
      findsNWidgets(2),
    );
  });

  testWidgets('live appends move the group avatar and author changes end it', (
    tester,
  ) async {
    final first = _textMsg(id: 'first', pubkey: 'alice', content: 'First');
    final next = _textMsg(
      id: 'next',
      pubkey: 'alice',
      content: 'Next',
      createdAt: 1010,
    );
    final other = _textMsg(
      id: 'other',
      pubkey: 'bob',
      content: 'Other',
      createdAt: 1020,
    );
    final notifier = _FakeMessagesNotifier([first]);
    await tester.pumpWidget(
      _buildTestable(messages: const [], messagesNotifier: notifier),
    );
    await tester.pumpAndSettle();
    Finder avatar(String id) => find.descendant(
      of: find.byKey(ValueKey('message-row-$id')),
      matching: find.byType(AvatarImage),
    );
    expect(avatar('first'), findsOneWidget);
    notifier.setMessages([first, next]);
    await tester.pumpAndSettle();
    expect(avatar('first'), findsNothing);
    expect(avatar('next'), findsOneWidget);
    notifier.setMessages([first, next, other]);
    await tester.pumpAndSettle();
    expect(avatar('next'), findsOneWidget);
    expect(avatar('other'), findsOneWidget);
    notifier.setMessages([first]);
    await tester.pumpAndSettle();
    expect(avatar('first'), findsOneWidget);
  });

  for (final gap in [301, 86400]) {
    testWidgets('author groups end across a $gap second gap', (tester) async {
      await tester.pumpWidget(
        _buildTestable(
          messages: [
            _textMsg(id: 'first', pubkey: 'alice', content: 'First'),
            _textMsg(
              id: 'next',
              pubkey: 'alice',
              content: 'Next',
              createdAt: 1000 + gap,
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      for (final id in ['first', 'next']) {
        final row = find.byKey(ValueKey('message-row-$id'));
        expect(
          find.descendant(of: row, matching: find.byType(AvatarImage)),
          findsOneWidget,
        );
        expect(find.byKey(ValueKey('message-author-$id')), findsOneWidget);
      }
    });
  }

  testWidgets(
    'thread replies use the same bubble and group-end avatar layout',
    (tester) async {
      final events = [
        _textMsg(id: threadIdRoot, pubkey: 'bob', content: 'Root'),
        _textMsg(
          id: 'first',
          pubkey: 'alice',
          content: 'First reply',
          createdAt: 1010,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
        _textMsg(
          id: 'last',
          pubkey: 'alice',
          content: 'Last reply',
          createdAt: 1020,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      ];
      final messages = formatTimeline(events);
      await tester.pumpWidget(
        _buildTestable(
          messages: events,
          home: ThreadDetailPage(
            threadHead: messages.firstWhere((m) => m.id == threadIdRoot),
            allMessages: messages,
            channelId: _channelId,
            currentPubkey: 'me',
            isMember: true,
            isArchived: false,
          ),
        ),
      );
      await tester.pumpAndSettle();
      final first = find.byKey(const ValueKey('thread-message-row-first'));
      final last = find.byKey(const ValueKey('thread-message-row-last'));
      expect(
        find.descendant(of: first, matching: find.byType(AvatarImage)),
        findsNothing,
      );
      expect(
        find.descendant(of: last, matching: find.byType(AvatarImage)),
        findsOneWidget,
      );
      expect(
        find.byWidgetPredicate(
          (widget) =>
              widget.key is ValueKey<String> &&
              (widget.key! as ValueKey<String>).value.startsWith(
                'message-text-bubble-',
              ),
        ),
        findsNWidgets(3),
      );
    },
  );
}

class _GroupedReactionActions implements ChannelActions {
  final removed = <String>[];
  final added = <String>[];
  @override
  Future<void> removeReaction(String id, String emoji) async => removed.add(id);
  @override
  Future<void> addReaction(
    String id,
    String emoji, {
    required String targetAuthor,
  }) async => added.add(id);
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _OfflineGroupedReactionActions implements ChannelActions {
  var attempts = 0;
  @override
  Future<void> addReaction(
    String id,
    String emoji, {
    required String targetAuthor,
  }) {
    attempts += 1;
    return Future.error(RelayNotConnectedError());
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
