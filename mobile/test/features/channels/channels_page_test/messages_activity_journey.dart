part of '../channels_page_test.dart';

void _messagesActivityJourney(
  Widget Function({
    required List<Override> overrides,
    bool messages,
    ConversationPaneController? pane,
    ConversationStepperSlot? conversationStepper,
    Widget? soloSliver,
  })
  buildTestable,
  SharedPreferences Function() prefs,
  List<Channel> testChannels,
) {
  testWidgets('Messages promotes and routes unread conversation activity', (
    tester,
  ) async {
    final pane = ConversationPaneController();
    addTearDown(pane.dispose);
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(800, 900);
    addTearDown(tester.view.reset);
    final stepper = ConversationStepperSlot();
    final mutes = _FakeChannelMutesNotifier();
    final general = testChannels.first;
    final threadOnly = Channel(
      id: 'threads-channel',
      name: 'team-updates',
      channelType: 'stream',
      visibility: 'private',
      description: '',
      createdBy: 'alice',
      createdAt: DateTime(2025),
      memberCount: 2,
      isMember: true,
    );
    final dm = testChannels.last;
    final solo = Channel(
      id: 'solo',
      name: 'Personal planning',
      channelType: 'stream',
      labels: const ['buzz.solo'],
      visibility: 'private',
      description: '',
      createdBy: 'aabb',
      createdAt: DateTime(2025),
      memberCount: 1,
      isMember: true,
    );
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    final read = _FakeReadStateNotifier(
      ReadStateState(
        isReady: true,
        pubkey: 'aabb',
        contexts: {
          general.id: now - 60,
          threadOnly.id: now - 60,
          solo.id: now - 60,
        },
        version: 1,
        forcedUnreadContexts: {dm.id: dm.id},
      ),
    );
    FeedItem event({
      required String id,
      required Channel channel,
      required int secondsAgo,
      String category = 'activity',
      List<List<String>> tags = const [],
    }) => FeedItem(
      id: id,
      kind: 9,
      pubkey: 'alice',
      content: 'Update',
      createdAt: now - secondsAgo,
      channelId: channel.id,
      channelName: channel.name,
      tags: tags,
      category: category,
    );
    final olderMention = event(
      id: threadIdOldDashRoot,
      channel: general,
      secondsAgo: 40,
      category: 'mention',
    );
    final latestMention = event(
      id: threadIdR1,
      channel: general,
      secondsAgo: 30,
      category: 'mention',
      tags: const [
        ['e', threadIdRoot, '', 'root'],
        ['e', threadIdParent, '', 'reply'],
      ],
    );
    final generalReply = event(
      id: threadIdA,
      channel: general,
      secondsAgo: 20,
      tags: const [
        ['e', threadIdRoot, '', 'root'],
        ['e', threadIdParent, '', 'reply'],
      ],
    );
    final otherReply = event(
      id: threadIdBroadcast,
      channel: threadOnly,
      secondsAgo: 10,
      tags: const [
        ['e', threadIdRoot1, '', 'reply'],
        ['broadcast', '1'],
      ],
    );
    await prefs().setString('messages-display.v1:test', '{"mode":"all"}');
    await tester.pumpWidget(
      buildTestable(
        messages: true,
        pane: pane,
        soloSliver: const MePage(sliver: true),
        conversationStepper: stepper,
        overrides: [
          mobileSectionOrderKeyProvider.overrideWithValue('test'),
          channelMutesProvider.overrideWith(() => mutes),
          channelsProvider.overrideWith(
            () => _FakeNotifier(
              [general, threadOnly, dm, solo],
              observedEventsByChannel: {
                solo.id: [_observed(id: 'solo-post', createdAt: now - 5)],
              },
            ),
          ),
          meGroupsProvider.overrideWith((_) => Stream.value(const MeGroups())),
          readStateProvider.overrideWith(() => read),
          activityProvider.overrideWith(
            () => _MessagesActivityTestFeed(
              HomeFeedResponse(
                mentions: [olderMention, latestMention],
                needsAction: const [],
                activity: [generalReply, otherReply],
                agentActivity: const [],
              ),
            ),
          ),
        ],
      ),
    );
    await tester.pumpAndSettle();

    double headingY(String label) => tester.getTopLeft(find.text(label)).dy;
    expect(headingY('Mentions'), lessThan(headingY('Threads')));
    expect(headingY('Threads'), lessThan(headingY('Unread')));
    expect(find.text('Team'), findsOneWidget);
    expect(find.text('Direct messages'), findsOneWidget);
    expect(find.text('Solo'), findsOneWidget);
    expect(find.text('general'), findsOneWidget);
    expect(find.text(solo.name), findsOneWidget);
    expect(find.byKey(ValueKey(dm.id)), findsOneWidget);
    expect(
      tester.widget<Text>(find.text(threadOnly.name)).style?.fontWeight,
      FontWeight.w600,
    );
    final title = tester.widget<Text>(find.text('general'));
    expect(title.style?.fontWeight, FontWeight.w400);
    expect(
      tester.widget<Text>(find.text(solo.name)).style?.fontWeight,
      FontWeight.w600,
    );
    expect(
      tester
          .widget<ConversationRowIcon>(
            find.ancestor(
              of: find.byKey(ValueKey('channel-icon-${general.id}')),
              matching: find.byType(ConversationRowIcon),
            ),
          )
          .emphasized,
      isFalse,
    );
    expect(
      tester
          .widget<ConversationRowIcon>(
            find.descendant(
              of: find.byKey(ValueKey(solo.id)),
              matching: find.byType(ConversationRowIcon),
            ),
          )
          .emphasized,
      isTrue,
    );

    void expectDestination(Channel channel, String eventId, String? parent) {
      expect(pane.selectedId, channel.id);
      final detail =
          pane.detailBuilder!(tester.element(find.byType(ChannelsPage)))
              as ChannelDetailPage;
      expect(detail.initialMessageId, eventId);
      expect(detail.initialThreadRootId, parent);
    }

    expect(stepper.step!(forward: true, unreadOnly: true), isTrue);
    expectDestination(general, latestMention.id, threadIdParent);
    await tester.pump();
    expect(stepper.step!(forward: true, unreadOnly: true), isTrue);
    expectDestination(threadOnly, otherReply.id, null);

    mutes.setMute(muted: true, relayMuted: true);
    await tester.pumpAndSettle();
    expect(find.text('Mentions'), findsOneWidget);
    read.markContextRead(msgContextKey(latestMention.id), now);
    await tester.pumpAndSettle();
    await tester.tap(find.text('general'));
    expectDestination(general, olderMention.id, null);

    read.markContextRead(msgContextKey(olderMention.id), now);
    await tester.pumpAndSettle();
    expect(find.text('Mentions'), findsNothing);
    await tester.tap(find.text('general'));
    expectDestination(general, generalReply.id, threadIdParent);

    await tester.longPress(find.text('general'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Mark read'));
    await tester.pumpAndSettle();
    expect(read.markedContexts[general.id], generalReply.createdAt);
    expect(find.text('general'), findsNothing);
    final seeAllTeam = find.bySemanticsLabel('See all Team');
    await tester.ensureVisible(seeAllTeam);
    await tester.tap(seeAllTeam);
    await tester.pumpAndSettle();
    expect(find.text('general'), findsOneWidget);
    expect(find.text('team-updates'), findsOneWidget);
    Navigator.of(tester.element(find.text('general'))).pop();
    await tester.pumpAndSettle();
    mutes.setMute(muted: false, relayMuted: false);
    await tester.pumpAndSettle();
    expect(find.text('Team'), findsOneWidget);
    expect(find.text('general'), findsOneWidget);
    expect(headingY('Team'), greaterThan(headingY('Unread')));

    read.markContextRead(solo.id, now);
    await tester.pumpAndSettle();
    expect(find.text('Solo'), findsOneWidget);
    expect(find.text(solo.name), findsOneWidget);
    expect(
      tester.widget<Text>(find.text(solo.name)).style?.fontWeight,
      FontWeight.w400,
    );
  });
}

class _MessagesActivityTestFeed extends ActivityNotifier {
  _MessagesActivityTestFeed(this.feed);

  final HomeFeedResponse feed;

  @override
  Future<HomeFeedResponse> build() async => feed;
}
