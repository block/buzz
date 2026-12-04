import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/fake_relay.dart';

const _channelId = '11111111-2222-4333-8444-555555555555';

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

void main() {
  testWidgets('a Search open reads a hit by ID only when the newest window '
      'lacks it, once however often it is reopened', (tester) async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final relay = FakeRelay();
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    NostrEvent message(String text, int createdAt) => relay.sign(
      kind: EventKind.streamMessage,
      content: text,
      createdAt: createdAt,
      tags: [
        ['h', _channelId],
      ],
    );
    // Two hits older than the newest window of 50 rows, and a recent one.
    final oldHit = message('old hit', now - 9000);
    final oldHit2 = message('second old hit', now - 8000);
    final recentHit = message('recent hit', now - 30);
    relay.seed([
      oldHit,
      oldHit2,
      for (var i = 0; i < 60; i++) message('filler $i', now - 7000 + i * 100),
      recentHit,
    ]);
    int idReads() =>
        relay.reqs
            .where(
              (req) => req
                  .skip(2)
                  .cast<Map<String, dynamic>>()
                  .any((filter) => filter.containsKey('ids')),
            )
            .length +
        relay.queries
            .where((filters) => filters.any((f) => f.containsKey('ids')))
            .length;

    Future<void> show(Widget page) => tester.pumpWidget(
      ProviderScope(
        overrides: [
          ...relay.overrides,
          savedPrefsProvider.overrideWithValue(prefs),
          appLifecycleProvider.overrideWith(_Resumed.new),
        ],
        child: MaterialApp(theme: AppTheme.light(), home: page),
      ),
    );
    var opens = 0;
    Widget hit(NostrEvent event) => ChannelDetailPage(
      // A new key per open, as the pane gives a reopened result.
      key: ValueKey(opens++),
      channel: _channel,
      initialMessageId: event.id,
      targetsAwaitWindow: true,
    );

    // A cold open of a recent hit waits for the window, which holds it,
    // through a failed first load and its Retry.
    relay.failQuery(
      (filter) => filter['top_level'] == true,
      body: '{"error":"query timed out"}',
    );
    await show(hit(recentHit));
    await tester.pumpAndSettle();
    expect(find.text('Failed to load messages'), findsOneWidget);
    expect(idReads(), 0);
    await tester.tap(find.text('Retry'));
    await tester.pumpAndSettle();
    expect(find.text('recent hit'), findsOneWidget);
    expect(idReads(), 0);

    // Re-taps while the read for an older hit is unanswered share it.
    final admitted = relay.holdReq();
    for (var tap = 0; tap < 4; tap++) {
      await show(hit(oldHit));
      await tester.pump();
    }
    expect(idReads(), 1);
    admitted.complete();
    await tester.pumpAndSettle();
    expect(find.text('old hit'), findsOneWidget);
    expect(idReads(), 1);

    // An open abandoned while offline sends nothing once back online.
    final authenticated = relay.holdAuth();
    relay.drop();
    await tester.pump(const Duration(seconds: 2));
    await show(hit(oldHit2));
    await tester.pump();
    await show(const SizedBox.shrink());
    authenticated.complete();
    await tester.pump(const Duration(seconds: 10));
    expect(idReads(), 1);

    // Opened again online, it reads the hit, once.
    await show(hit(oldHit2));
    await tester.pumpAndSettle();
    expect(find.text('second old hit'), findsOneWidget);
    expect(idReads(), 2);

    // A chat left long enough to stop following live catches up on reopen,
    // and that window holds a hit newer than its cached rows.
    await show(const SizedBox.shrink());
    await tester.pump(const Duration(seconds: 31));
    final newerHit = message('newer hit', now - 5);
    relay.seed([newerHit]);
    await show(hit(newerHit));
    await tester.pumpAndSettle();
    expect(find.text('newer hit'), findsOneWidget);
    expect(idReads(), 2);
  });

  testWidgets('other opens read a target at once, and a reopen that joined '
      'a read that timed out offline still lands on it', (tester) async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final relay = FakeRelay();
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    NostrEvent message(String text, int createdAt) => relay.sign(
      kind: EventKind.streamMessage,
      content: text,
      createdAt: createdAt,
      tags: [
        ['h', _channelId],
      ],
    );
    final oldHit = message('old hit', now - 9000);
    final recentHit = message('recent hit', now - 30);
    relay.seed([
      oldHit,
      for (var i = 0; i < 60; i++) message('filler $i', now - 7000 + i * 100),
      recentHit,
    ]);
    int idReads() => relay.reqs
        .where(
          (req) => req
              .skip(2)
              .cast<Map<String, dynamic>>()
              .any((filter) => filter.containsKey('ids')),
        )
        .length;
    Future<void> show(Widget page) => tester.pumpWidget(
      ProviderScope(
        overrides: [
          ...relay.overrides,
          savedPrefsProvider.overrideWithValue(prefs),
          appLifecycleProvider.overrideWith(_Resumed.new),
        ],
        child: MaterialApp(theme: AppTheme.light(), home: page),
      ),
    );
    var opens = 0;
    // An Activity, push or link open: no wait for the window.
    Widget open(NostrEvent event) => ChannelDetailPage(
      key: ValueKey(opens++),
      channel: _channel,
      initialMessageId: event.id,
    );

    await show(open(recentHit));
    await tester.pumpAndSettle();
    expect(find.text('recent hit'), findsOneWidget);
    expect(idReads(), 1, reason: 'a cold open reads its target at once');

    // Offline: the first open's read is held, its page closes, and a
    // reopen 7 s later joins that read just before it times out.
    final authenticated = relay.holdAuth();
    relay.drop();
    await tester.pump(const Duration(seconds: 2));
    await show(open(oldHit));
    await tester.pump(const Duration(seconds: 1));
    await show(const SizedBox.shrink());
    await tester.pump(const Duration(seconds: 6));
    await show(open(oldHit));
    await tester.pump(const Duration(seconds: 3));
    authenticated.complete();
    await tester.pumpAndSettle();
    expect(find.text('old hit'), findsOneWidget);
    expect(idReads(), 2);
  });
}

class _Resumed extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;
}
