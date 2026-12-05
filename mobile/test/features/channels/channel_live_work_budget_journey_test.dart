import 'dart:convert';

import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/features/channels/channel_messages_provider.dart';
import 'package:buzz/features/channels/channel_timeline_projection.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/compose_bar.dart';
import 'package:buzz/features/channels/thread_detail_page.dart';
import 'package:buzz/features/channels/thread_replies_provider.dart';
import 'package:buzz/features/channels/timeline_message.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/fake_relay.dart';

const _channelId = '11111111-2222-4333-8444-555555555555';
const _otherChannelId = '22222222-3333-4444-8555-666666666666';

final _channel = Channel(
  id: _channelId,
  name: 'general',
  channelType: 'stream',
  visibility: 'open',
  description: 'General discussion',
  createdBy: 'abc123',
  createdAt: DateTime(2025),
  memberCount: 5,
  isMember: true,
);

typedef _BurstCase = ({
  String name,
  List<NostrEvent> Function() buildEvents,
  int maxTimelinePublishes,
  int minChannelsPublishes,
  int? maxChannelsPublishes,
  int maxComposeBuilds,
  bool expectUnchangedTimelineIdentity,
  bool expectUntouchedRowReuse,
  void Function(WidgetTester tester)? verifyVisible,
});

void main() {
  testWidgets('live burst work budgets hold across messages, replies/summaries, '
      'reactions, edits, deletes, and duplicates', (tester) async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    tester.view.physicalSize = const Size(390, 1400);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);

    final relay = FakeRelay();
    final alice = nostr.Keys('a' * 64);
    final bob = nostr.Keys('b' * 64);
    const baseTime = 1700000000;

    NostrEvent post(
      String text,
      int createdAt, {
      String channelId = _channelId,
      nostr.Keys? author,
      List<List<String>> extraTags = const [],
    }) => relay.sign(
      kind: EventKind.streamMessageV2,
      content: text,
      createdAt: createdAt,
      author: author ?? alice,
      tags: [
        ['h', channelId],
        ...extraTags,
      ],
    );

    NostrEvent summary({
      required String rootId,
      required int count,
      required int createdAt,
    }) => NostrEvent(
      id: 'summary-$rootId-$count-$createdAt',
      pubkey: 'relay',
      createdAt: createdAt,
      kind: EventKind.channelThreadSummary,
      tags: [
        ['h', _channelId],
        ['e', rootId],
      ],
      content: jsonEncode({
        'reply_count': count,
        'descendant_count': count,
        'last_reply_at': createdAt,
        'participants': [bob.public],
      }),
      sig: 'sig',
    );

    final membership = relay.sign(
      kind: 39002,
      createdAt: baseTime,
      tags: [
        ['d', _channelId],
        ['p', relay.pubkey],
        ['p', alice.public],
        ['p', bob.public],
      ],
    );
    final metadata = relay.sign(
      kind: 39000,
      createdAt: baseTime,
      tags: [
        ['d', _channelId],
        ['name', 'general'],
        ['t', 'stream'],
        ['public'],
      ],
    );

    final otherMembership = relay.sign(
      kind: 39002,
      createdAt: baseTime,
      tags: [
        ['d', _otherChannelId],
        ['p', relay.pubkey],
        ['p', alice.public],
      ],
    );
    final otherMetadata = relay.sign(
      kind: 39000,
      createdAt: baseTime,
      tags: [
        ['d', _otherChannelId],
        ['name', 'random'],
        ['t', 'stream'],
        ['public'],
      ],
    );

    final deleteTargets = [
      for (var i = 0; i < 6; i++) post('delete-me-$i', baseTime + 1 + i),
    ];
    final editTarget = post('original body', baseTime + 20, author: alice);
    final untouchedRoot = post('untouched sibling', baseTime + 25, author: bob);
    final threadRoot = post('thread root', baseTime + 30, author: alice);
    final initialSummary = summary(
      rootId: threadRoot.id,
      count: 1,
      createdAt: baseTime + 31,
    );

    relay.seed([
      membership,
      metadata,
      otherMembership,
      otherMetadata,
      ...deleteTargets,
      editTarget,
      untouchedRoot,
      threadRoot,
      initialSummary,
    ]);

    await tester.pumpWidget(
      ProviderScope(
        overrides: [
          ...relay.overrides,
          savedPrefsProvider.overrideWithValue(prefs),
          appLifecycleProvider.overrideWith(_Resumed.new),
        ],
        child: MaterialApp(
          theme: AppTheme.light(),
          home: ChannelDetailPage(channel: _channel),
        ),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('thread root'), findsOneWidget);
    expect(find.text('1 reply'), findsOneWidget);
    expect(find.text('untouched sibling'), findsOneWidget);

    final container = ProviderScope.containerOf(
      tester.element(find.byType(ChannelDetailPage)),
    );
    // Ensure channelsProvider is settled and both live subscriptions are open.
    await container.read(channelsProvider.future);
    await container.read(channelsProvider.notifier).waitForUnreadCatchUp();
    await tester.pumpAndSettle();

    // Derive live burst timestamps strictly from established REQ `since`
    // values (no wall-clock reads) and verify both expected live subscriptions
    // are active before any burst runs.
    final liveFilters = relay.reqs
        .expand((req) => req.skip(2).cast<Map<String, dynamic>>())
        .where((filter) => filter['since'] is int)
        .toList();
    bool coversChannel(Map<String, dynamic> filter, String channelId) {
      final channels = filter['#h'];
      return channels is List && channels.contains(channelId);
    }

    expect(
      liveFilters.where((filter) => coversChannel(filter, _channelId)),
      isNotEmpty,
      reason: 'active channel live REQ must be established before bursts',
    );
    expect(
      liveFilters.where((filter) => coversChannel(filter, _otherChannelId)),
      isNotEmpty,
      reason: 'other-channel live REQ must be established before bursts',
    );
    var liveTs =
        liveFilters
            .map((filter) => filter['since'] as int)
            .reduce((maxTs, ts) => ts > maxTs ? ts : maxTs) +
        10;

    var timelinePublishes = 0;
    var channelsPublishes = 0;
    var composeBuilds = 0;

    final timelineSub = container.listen(
      channelMessagesProvider(_channelId),
      (_, _) => timelinePublishes++,
    );
    final channelsSub = container.listen(
      channelsProvider,
      (_, _) => channelsPublishes++,
    );
    addTearDown(() {
      timelineSub.close();
      channelsSub.close();
    });

    final previousRebuildHook = debugOnRebuildDirtyWidget;
    addTearDown(() => debugOnRebuildDirtyWidget = previousRebuildHook);
    debugOnRebuildDirtyWidget = (element, builtOnce) {
      if (element.widget is ComposeBar) {
        composeBuilds++;
      }
      previousRebuildHook?.call(element, builtOnce);
    };

    final burstMessages = <NostrEvent>[];
    late int otherLastTs;
    final cases = <_BurstCase>[
      (
        name: 'reactions burst',
        buildEvents: () {
          final events = [
            for (var i = 0; i < 10; i++)
              relay.sign(
                kind: EventKind.reaction,
                content: '+',
                createdAt: liveTs + i,
                author: i.isEven ? alice : bob,
                tags: [
                  ['h', _channelId],
                  ['e', threadRoot.id],
                ],
              ),
          ];
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 1,
        minChannelsPublishes: 0,
        maxChannelsPublishes: 0,
        maxComposeBuilds: 1,
        expectUnchangedTimelineIdentity: false,
        expectUntouchedRowReuse: true,
        verifyVisible: null,
      ),
      (
        name: 'edits burst',
        buildEvents: () {
          final events = [
            for (var i = 0; i < 8; i++)
              relay.sign(
                kind: EventKind.streamMessageEdit,
                content: 'edited-body-$i',
                createdAt: liveTs + i,
                author: alice,
                tags: [
                  ['h', _channelId],
                  ['e', editTarget.id],
                ],
              ),
          ];
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 1,
        minChannelsPublishes: 0,
        maxChannelsPublishes: 0,
        maxComposeBuilds: 2,
        expectUnchangedTimelineIdentity: false,
        expectUntouchedRowReuse: true,
        verifyVisible: (_) {
          expect(find.textContaining('edited-body-7'), findsOneWidget);
        },
      ),
      (
        name: 'replies plus 39005 summaries burst',
        buildEvents: () {
          final events = <NostrEvent>[];
          for (var i = 0; i < 8; i++) {
            final ts = liveTs + i;
            events.add(
              post(
                'thread-reply-$i',
                ts,
                author: bob,
                extraTags: [
                  ['e', threadRoot.id, '', 'root'],
                  ['e', threadRoot.id, '', 'reply'],
                ],
              ),
            );
            events.add(
              summary(rootId: threadRoot.id, count: 2 + i, createdAt: ts),
            );
          }
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 1,
        minChannelsPublishes: 0,
        maxChannelsPublishes: null,
        maxComposeBuilds: 1,
        expectUnchangedTimelineIdentity: false,
        expectUntouchedRowReuse: true,
        verifyVisible: (_) {
          expect(find.text('9 replies'), findsOneWidget);
        },
      ),
      (
        name:
            'summary-only 39005 burst keeps timeline identity and redraws footer',
        buildEvents: () {
          final events = [
            for (var i = 0; i < 5; i++)
              summary(
                rootId: threadRoot.id,
                count: 10 + i,
                createdAt: liveTs + i,
              ),
          ];
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 0,
        minChannelsPublishes: 0,
        maxChannelsPublishes: 0,
        maxComposeBuilds: 1,
        expectUnchangedTimelineIdentity: true,
        expectUntouchedRowReuse: true,
        verifyVisible: (_) {
          expect(find.text('9 replies'), findsNothing);
          expect(find.text('14 replies'), findsOneWidget);
        },
      ),
      (
        name: 'deletes burst',
        buildEvents: () {
          final events = [
            for (var i = 0; i < deleteTargets.length; i++)
              relay.sign(
                kind: EventKind.deletion,
                content: '',
                createdAt: liveTs + i,
                author: alice,
                tags: [
                  ['h', _channelId],
                  ['e', deleteTargets[i].id],
                ],
              ),
          ];
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 1,
        minChannelsPublishes: 0,
        maxChannelsPublishes: null,
        maxComposeBuilds: 1,
        expectUnchangedTimelineIdentity: false,
        expectUntouchedRowReuse: true,
        verifyVisible: (_) {
          for (final target in deleteTargets) {
            expect(find.text(target.content), findsNothing);
          }
        },
      ),
      (
        name: 'messages burst from another user',
        buildEvents: () {
          burstMessages
            ..clear()
            ..addAll([
              for (var i = 0; i < 12; i++)
                post('live-msg-$i', liveTs + i, author: alice),
            ]);
          liveTs += 20;
          return burstMessages;
        },
        maxTimelinePublishes: 1,
        minChannelsPublishes: 1,
        maxChannelsPublishes: null,
        maxComposeBuilds: 1,
        expectUnchangedTimelineIdentity: false,
        expectUntouchedRowReuse: true,
        verifyVisible: (_) {
          expect(find.text('live-msg-11'), findsOneWidget);
        },
      ),
      (
        name: 'messages burst in another channel does not rebuild composer',
        buildEvents: () {
          final events = [
            for (var i = 0; i < 8; i++)
              post(
                'other-channel-msg-$i',
                liveTs + i,
                channelId: _otherChannelId,
                author: alice,
              ),
          ];
          otherLastTs = liveTs + 7;
          liveTs += 20;
          return events;
        },
        maxTimelinePublishes: 0,
        minChannelsPublishes: 1,
        maxChannelsPublishes: null,
        maxComposeBuilds: 0,
        expectUnchangedTimelineIdentity: true,
        expectUntouchedRowReuse: false,
        verifyVisible: (_) {
          final otherChannel = container
              .read(channelsProvider)
              .value!
              .firstWhere((channel) => channel.id == _otherChannelId);
          expect(
            otherChannel.lastMessageAt,
            DateTime.fromMillisecondsSinceEpoch(
              otherLastTs * 1000,
              isUtc: true,
            ),
            reason:
                'other-channel burst must advance lastMessageAt before '
                'asserting zero composer rebuilds',
          );
          expect(
            container
                .read(channelsProvider.notifier)
                .activityFor(_otherChannelId)
                .at,
            isNotNull,
            reason:
                'other-channel burst must advance channel activity before '
                'asserting zero composer rebuilds',
          );
        },
      ),
      (
        name: 'duplicate message re-delivery burst',
        buildEvents: () => List<NostrEvent>.of(burstMessages.take(8)),
        maxTimelinePublishes: 0,
        minChannelsPublishes: 0,
        maxChannelsPublishes: 0,
        maxComposeBuilds: 0,
        expectUnchangedTimelineIdentity: true,
        expectUntouchedRowReuse: false,
        verifyVisible: null,
      ),
    ];

    final projectionProvider = channelTimelineProjectionProvider((
      channelId: _channelId,
      personal: false,
      allowPreview: false,
    ));
    final untouchedKey = ValueKey('channel-message-send-${untouchedRoot.id}');

    for (final scenario in cases) {
      // Settle any pending reading-dwell timers from the prior scenario
      // before resetting counters for this burst.
      await tester.pump(const Duration(milliseconds: 500));
      await tester.pump();

      final eventsBefore = container
          .read(channelMessagesProvider(_channelId))
          .value!;
      final projectionEventsBefore = container
          .read(projectionProvider)
          .messages
          .value;
      final untouchedWidgetBefore = scenario.expectUntouchedRowReuse
          ? tester.widget(find.byKey(untouchedKey))
          : null;

      timelinePublishes = 0;
      channelsPublishes = 0;
      composeBuilds = 0;

      for (final event in scenario.buildEvents()) {
        relay.deliver(event);
      }
      // Drive the real 16ms RelaySessionNotifier buffer flush explicitly,
      // then pump microtasks and frames deterministically.
      await tester.pump(const Duration(milliseconds: 20));
      await tester.pump();
      await tester.pump();

      expect(
        timelinePublishes,
        lessThanOrEqualTo(scenario.maxTimelinePublishes),
        reason: '${scenario.name}: timeline publishes per flush',
      );
      if (scenario.minChannelsPublishes > 0) {
        expect(
          channelsPublishes,
          greaterThanOrEqualTo(scenario.minChannelsPublishes),
          reason: '${scenario.name}: channelsProvider must observe delivery',
        );
      }
      if (scenario.maxChannelsPublishes != null) {
        expect(
          channelsPublishes,
          lessThanOrEqualTo(scenario.maxChannelsPublishes!),
          reason: '${scenario.name}: channelsProvider publishes',
        );
      }
      expect(
        composeBuilds,
        lessThanOrEqualTo(scenario.maxComposeBuilds),
        reason: '${scenario.name}: ComposeBar rebuilds',
      );
      if (scenario.expectUnchangedTimelineIdentity) {
        expect(
          identical(
            container.read(channelMessagesProvider(_channelId)).value,
            eventsBefore,
          ),
          isTrue,
          reason: '${scenario.name}: channelMessagesProvider list identity',
        );
        expect(
          identical(
            container.read(projectionProvider).messages.value,
            projectionEventsBefore,
          ),
          isTrue,
          reason: '${scenario.name}: projection events identity',
        );
      }
      if (scenario.expectUntouchedRowReuse) {
        expect(
          identical(
            tester.widget(find.byKey(untouchedKey)),
            untouchedWidgetBefore,
          ),
          isTrue,
          reason: '${scenario.name}: untouched row widget reuse',
        );
      }
      scenario.verifyVisible?.call(tester);
    }

    // Composer growth rebuilds must not recompute main timeline entries or
    // membership grouping.
    var mainEntryBuilds = 0;
    var membershipGroupBuilds = 0;
    final prevEntriesHook = debugOnBuildMainTimelineEntries;
    final prevGroupHook = debugOnGroupMembershipEntries;
    addTearDown(() {
      debugOnBuildMainTimelineEntries = prevEntriesHook;
      debugOnGroupMembershipEntries = prevGroupHook;
    });
    debugOnBuildMainTimelineEntries = () {
      mainEntryBuilds++;
      prevEntriesHook?.call();
    };
    debugOnGroupMembershipEntries = () {
      membershipGroupBuilds++;
      prevGroupHook?.call();
    };

    await tester.tap(find.text('Message'));
    await tester.pumpAndSettle();
    await tester.enterText(find.byType(TextField), 'one\ntwo\nthree\nfour');
    await tester.pumpAndSettle();
    expect(
      mainEntryBuilds,
      0,
      reason: 'composer growth must not re-run buildMainTimelineEntries',
    );
    expect(
      membershipGroupBuilds,
      0,
      reason: 'composer growth must not re-run groupMembershipTimelineEntries',
    );

    // Tapping a cached row's thread footer reads the latest timeline snapshot
    // at tap time and opens the thread; live replies then fold directly into
    // the open thread with zero additional relay queries and one publication
    // per burst (zero for a replay).
    await tester.tap(find.text('14 replies'));
    await tester.pumpAndSettle();
    expect(find.byType(ThreadDetailPage), findsOneWidget);

    final threadArgs = ThreadRepliesArgs(
      channelId: _channelId,
      rootId: threadRoot.id,
    );
    var liveReplyPublications = 0;
    final liveReplySub = container.listen(
      threadLiveRepliesProvider(threadArgs),
      (_, _) => liveReplyPublications++,
    );
    addTearDown(liveReplySub.close);

    final queriesBeforeOpenThreadBurst = relay.queries.length;
    final reqsBeforeOpenThreadBurst = relay.reqs.length;
    final openThreadBurstReplies = [
      for (var i = 0; i < 6; i++)
        post(
          'open-thread-reply-$i',
          liveTs + i,
          author: bob,
          extraTags: [
            ['e', threadRoot.id, '', 'root'],
            ['e', threadRoot.id, '', 'reply'],
          ],
        ),
    ];
    for (final reply in openThreadBurstReplies) {
      relay.deliver(reply);
    }
    liveTs += 20;
    await tester.pump(const Duration(milliseconds: 20));
    await tester.pumpAndSettle();

    expect(find.text('open-thread-reply-5'), findsOneWidget);
    expect(
      liveReplyPublications,
      1,
      reason:
          'six-reply live burst must publish threadLiveRepliesProvider once',
    );

    // Replaying the same six replies (as freshly deserialized copies, matching
    // WebSocket replay) must not republish threadLiveRepliesProvider or query.
    for (final reply in openThreadBurstReplies) {
      relay.deliver(NostrEvent.fromJson(reply.toJson()));
    }
    await tester.pump(const Duration(milliseconds: 20));
    await tester.pumpAndSettle();
    expect(
      liveReplyPublications,
      1,
      reason:
          'replaying folded replies must not republish threadLiveRepliesProvider',
    );
    expect(
      relay.queries.length,
      queriesBeforeOpenThreadBurst,
      reason: 'live replies in an open thread must not re-query the relay',
    );
    final extraThreadReqs = relay.reqs
        .sublist(reqsBeforeOpenThreadBurst)
        .where(
          (req) => req
              .skip(2)
              .any(
                (f) =>
                    f is! Map ||
                    f['kinds'] is! List ||
                    (f['kinds'] as List).length != 1 ||
                    (f['kinds'] as List).first != EventKind.profile,
              ),
        );
    expect(
      extraThreadReqs,
      isEmpty,
      reason: 'live replies in an open thread must not open new thread REQs',
    );
  });

  testWidgets('long scroll reuses LRU-cached rows past 400 and huddle end '
      'updates its card without rebuilding untouched siblings', (tester) async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    tester.view.physicalSize = const Size(390, 900);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);

    final relay = FakeRelay();
    final alice = nostr.Keys('a' * 64);
    final bob = nostr.Keys('b' * 64);
    const baseTime = 1700000000;
    const historyCount = 460;

    final membership = relay.sign(
      kind: 39002,
      createdAt: baseTime,
      tags: [
        ['d', _channelId],
        ['p', relay.pubkey],
        ['p', alice.public],
        ['p', bob.public],
      ],
    );
    final metadata = relay.sign(
      kind: 39000,
      createdAt: baseTime,
      tags: [
        ['d', _channelId],
        ['name', 'general'],
        ['t', 'stream'],
        ['public'],
      ],
    );

    final history = <NostrEvent>[
      for (var i = 0; i < historyCount; i++)
        relay.sign(
          kind: EventKind.streamMessageV2,
          content: 'history-row-$i',
          createdAt: baseTime + 10 + i * 2,
          author: i.isEven ? alice : bob,
          tags: [
            ['h', _channelId],
          ],
        ),
    ];
    const huddleRoomId = '11111111-1111-4111-8111-111111111111';
    final huddleStart = relay.sign(
      kind: EventKind.huddleStarted,
      content: jsonEncode({
        'ephemeral_channel_id': huddleRoomId,
        'channel_name': 'general',
      }),
      createdAt: baseTime + 10 + historyCount * 2,
      author: alice,
      tags: [
        ['h', _channelId],
      ],
    );
    final untouchedSibling = relay.sign(
      kind: EventKind.streamMessageV2,
      content: 'sibling-after-huddle',
      createdAt: baseTime + 12 + historyCount * 2,
      author: bob,
      tags: [
        ['h', _channelId],
      ],
    );

    relay.seed([
      membership,
      metadata,
      ...history,
      huddleStart,
      untouchedSibling,
    ]);

    await tester.pumpWidget(
      ProviderScope(
        overrides: [
          ...relay.overrides,
          savedPrefsProvider.overrideWithValue(prefs),
          appLifecycleProvider.overrideWith(_Resumed.new),
        ],
        child: MaterialApp(
          theme: AppTheme.light(),
          home: ChannelDetailPage(channel: _channel),
        ),
      ),
    );
    await tester.pumpAndSettle();

    final container = ProviderScope.containerOf(
      tester.element(find.byType(ChannelDetailPage)),
    );
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    while ((container.read(channelMessagesProvider(_channelId)).value?.length ??
            0) <
        historyCount + 2) {
      expect(await notifier.fetchOlder(), isTrue);
    }
    await tester.pumpAndSettle();

    // A live huddleEnded event updates the huddle start card via huddleEndedAt
    // while leaving an untouched sibling row widget identical.
    final siblingKey = ValueKey('channel-message-send-${untouchedSibling.id}');
    final siblingBefore = tester.widget(find.byKey(siblingKey));
    final huddleBefore = tester.widget(
      find.byKey(ValueKey('channel-message-send-${huddleStart.id}')),
    );

    final liveFilters = relay.reqs
        .expand((req) => req.skip(2).cast<Map<String, dynamic>>())
        .where((filter) => filter['since'] is int);
    final liveTs =
        liveFilters
            .map((filter) => filter['since'] as int)
            .reduce((a, b) => a > b ? a : b) +
        10;
    relay.deliver(
      relay.sign(
        kind: EventKind.huddleEnded,
        content: jsonEncode({'ephemeral_channel_id': huddleRoomId}),
        createdAt: liveTs,
        author: alice,
        tags: [
          ['h', _channelId],
        ],
      ),
    );
    await tester.pump(const Duration(milliseconds: 20));
    await tester.pumpAndSettle();

    expect(
      identical(tester.widget(find.byKey(siblingKey)), siblingBefore),
      isTrue,
      reason: 'live huddleEnded must not rebuild untouched sibling rows',
    );
    expect(
      identical(
        tester.widget(
          find.byKey(ValueKey('channel-message-send-${huddleStart.id}')),
        ),
        huddleBefore,
      ),
      isFalse,
      reason: 'live huddleEnded must refresh its huddle start card',
    );

    // Scroll up past 400 unique rows, capturing midpoint rows around ~250 rows
    // deep, then scroll past 420+ rows (which wiped the 400-row cache before
    // LRU), and return to the midpoint to verify cached row reuse.
    final list = find.byKey(const ValueKey('channel-message-list'));
    final viewport = find.descendant(
      of: list,
      matching: find.byType(Scrollable),
    );
    final position = tester.state<ScrollableState>(viewport.first).position;

    Map<Key, Widget> mountedRows() => {
      for (final element in find.byWidgetPredicate((widget) {
        final key = widget.key;
        return key is ValueKey<String> &&
            key.value.startsWith('channel-message-send-');
      }).evaluate())
        element.widget.key!: element.widget,
    };

    final seenKeys = <Key>{};
    void recordSeen() => seenKeys.addAll(mountedRows().keys);
    recordSeen();

    Future<void> scrollStep(double targetOffset) async {
      position.jumpTo(targetOffset.clamp(0.0, position.maxScrollExtent));
      await tester.pump();
      recordSeen();
    }

    // 1. Scroll up past capacity (400) to ~450 unique rows, capturing a probe
    // window around ~75 rows deep (still in cache at 450, right at the front
    // of FIFO's eviction queue) and a midpoint window around ~250 rows deep.
    late double nearProbeOffset;
    late Map<Key, Widget> nearProbeRows;
    var capturedNearProbe = false;
    late double midProbeOffset;
    late Map<Key, Widget> midProbeRows;
    var capturedMidProbe = false;
    while (seenKeys.length < 450 &&
        position.pixels < position.maxScrollExtent - 1) {
      await scrollStep(position.pixels + 500);
      if (!capturedNearProbe && seenKeys.length >= 75) {
        nearProbeOffset = position.pixels;
        nearProbeRows = mountedRows();
        capturedNearProbe = true;
      }
      if (!capturedMidProbe && seenKeys.length >= 250) {
        midProbeOffset = position.pixels;
        midProbeRows = mountedRows();
        capturedMidProbe = true;
      }
    }
    expect(
      capturedNearProbe && capturedMidProbe,
      isTrue,
      reason: 'must capture near (~75) and midpoint (~250) rows outbound',
    );
    expect(
      seenKeys.length,
      greaterThan(440),
      reason: 'outbound scroll must exceed 400 by >40 rows',
    );

    // 2. Scroll back to midpoint (~250): catches wipe-at-400.
    while (position.pixels > midProbeOffset + 1) {
      final next = (position.pixels - 500).clamp(
        midProbeOffset,
        position.pixels,
      );
      position.jumpTo(next);
      await tester.pump();
    }
    final midReturnRows = mountedRows();
    final midRevisited = midProbeRows.keys
        .where(midReturnRows.containsKey)
        .toList();
    expect(
      midRevisited.length,
      greaterThanOrEqualTo(5),
      reason: 'return scroll must revisit the midpoint rows',
    );
    final midReused = midRevisited
        .where((key) => identical(midProbeRows[key], midReturnRows[key]))
        .length;
    expect(
      midReused,
      greaterThanOrEqualTo((midRevisited.length * 3) ~/ 4),
      reason:
          'LRU row cache must reuse midpoint rows after scrolling past 400 '
          '(reused $midReused/${midRevisited.length})',
    );

    // 3. Continue scrolling down through nearProbeOffset (~75) all the way to
    // offset 0. Passing nearProbeOffset refreshes those rows to the MRU end in
    // LRU while FIFO leaves them next to evict; reaching offset 0 re-inserts
    // the ~50 previously-evicted newest rows, which evicts nearProbeRows under
    // FIFO but evicts the distant ~400+ rows under LRU.
    while (position.pixels > 1) {
      final next = (position.pixels - 500).clamp(0.0, position.pixels);
      position.jumpTo(next);
      await tester.pump();
    }

    // 4. Scroll slightly back up to nearProbeOffset (~75): LRU retains the
    // rows refreshed in step 3, whereas FIFO evicted them at offset 0.
    while (position.pixels < nearProbeOffset - 1) {
      final next = (position.pixels + 500).clamp(
        position.pixels,
        nearProbeOffset,
      );
      position.jumpTo(next);
      await tester.pump();
    }
    final nearReturnRows = mountedRows();
    final nearRevisited = nearProbeRows.keys
        .where(nearReturnRows.containsKey)
        .toList();
    expect(
      nearRevisited.length,
      greaterThanOrEqualTo(5),
      reason: 'return to nearProbeOffset must revisit the ~75-deep rows',
    );
    final nearReused = nearRevisited
        .where((key) => identical(nearProbeRows[key], nearReturnRows[key]))
        .length;
    expect(
      nearReused,
      greaterThanOrEqualTo((nearRevisited.length * 3) ~/ 4),
      reason:
          'LRU recency refresh must retain ~75-deep rows across the offset-0 '
          'eviction boundary where FIFO evicts them '
          '(reused $nearReused/${nearRevisited.length})',
    );
  });
}

class _Resumed extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;
}
