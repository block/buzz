import 'package:buzz/features/channels/queued_event_journal.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/settings/follow_up_behavior.dart';
import 'dart:typed_data';
import 'dart:convert';
import 'dart:io';
import 'package:buzz/shared/crypto/nip44.dart';
import 'package:buzz/features/channels/solo_queue_store.dart';
import 'package:buzz/features/channels/composer_send_origin.dart';
import 'package:buzz/features/channels/queued_follow_up_row.dart';
import 'package:buzz/features/channels/agent_activity/observer_models.dart';
import 'package:buzz/features/channels/agent_activity/observer_subscription.dart';
import 'package:buzz/features/channels/solo_follow_ups.dart';
import 'package:buzz/shared/me/me_sync.dart';
import 'package:buzz/shared/theme/theme_provider.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';

class _Sync extends Fake implements MeSync {
  @override
  final key = Uint8List(32);
}

class _Activity extends ObserverRelayNotifier {
  @override
  ObserverRelayState build() => const ObserverRelayState.initial();

  void start(String channel) => complete(channel, 4, kind: 'turn_started');

  void complete(String channel, int seq, {String kind = 'turn_completed'}) {
    state = ObserverRelayState(
      connection: ObserverConnectionState.open,
      framesByAgent: {
        'agent': [
          ObserverFrame(
            seq: seq,
            timestamp: DateTime.now()
                .toUtc()
                .add(Duration(seconds: seq))
                .toIso8601String(),
            kind: kind,
            channelId: channel,
          ),
        ],
      },
    );
  }
}

void main() {
  test(
    'migrates the old queue and restores large edits with independent encrypted rows',
    () async {
      final key = Uint8List(32);
      const scope = 'account/community/chat';
      final legacy = {
        'text': 'legacy',
        'mentions': [],
        'media': [],
        'agent': 'agent',
      };
      SharedPreferences.setMockInitialValues({
        'solo-follow-ups.v1.$scope': nip44Encrypt(key, jsonEncode([legacy])),
      });
      final prefs = await SharedPreferences.getInstance();
      final directory = await Directory.systemTemp.createTemp('solo-queue');
      addTearDown(() => directory.delete(recursive: true));
      final path = '${directory.path}/queue.sqlite';
      final container = ProviderContainer(
        overrides: [queueDatabasePath.overrideWithValue(path)],
      );
      addTearDown(container.dispose);
      final db = container.read(queueDatabase);
      final store = SoloQueueStore(scope, prefs, () => key, db, path: path);
      await store.ready;
      expect(store.rows.single, legacy);
      store.editing = {...legacy, 'text': '😀' * 20000};
      await store.save();
      expect(prefs.containsKey(store.oldKey), isFalse);
      final before =
          (jsonDecode(db.select('SELECT ids FROM queue_order').single['ids'])
              as List);
      expect(before, hasLength(2));
      expect(
        SoloQueueStore(scope, prefs, () => key, db).editing!['text'],
        '😀' * 20000,
      );
      store.editing!['text'] = 'changed';
      await store.save();
      final after =
          (jsonDecode(db.select('SELECT ids FROM queue_order').single['ids'])
              as List);
      expect(after.first, before.first);
      expect(after.last, isNot(before.last));
      final reopened = SoloQueueStore(scope, prefs, () => key, db);
      expect(reopened.rows.single, legacy);
      expect(reopened.editing!['text'], 'changed');
    },
  );
  testWidgets('journals transmitted narration with its fallback before retry', (
    tester,
  ) async {
    SharedPreferences.setMockInitialValues({'solo-queue-follow-ups': true});
    final prefs = await SharedPreferences.getInstance();
    final container = ProviderContainer(
      overrides: [
        savedPrefsProvider.overrideWithValue(prefs),
        meSyncProvider.overrideWithValue(_Sync()),
        observerRelayProvider.overrideWith(() => _Activity()),
      ],
    );
    addTearDown(container.dispose);
    final event = NostrEvent(
      id: 'event',
      pubkey: 'author',
      createdAt: 1,
      kind: EventKind.streamMessage,
      content: 'Alex waves',
      tags: [
        ['h', 'chat'],
        ['treatment', 'action'],
      ],
      sig: 'signature',
    );
    var busy = true;
    Future<void> show() => tester.pumpWidget(
      UncontrolledProviderScope(
        container: container,
        child: MaterialApp(
          home: Scaffold(
            body: SoloFollowUps(
              scope: 'identity/chat',
              channelId: 'chat',
              agent: 'agent',
              connected: true,
              busy: busy,
              composer:
                  (submit, [text, queue, onEditChanged, removeEmptyEdit]) =>
                      Column(
                        children: [
                          ?queue,
                          TextButton(
                            onPressed: () => submit('/me waves', []),
                            child: const Text('Submit'),
                          ),
                        ],
                      ),
              send: (text, mentions, {mediaTags = const []}) async {
                await QueuedEventJournal.current!.persist(event);
                throw Exception('Lost acknowledgement');
              },
            ),
          ),
        ),
      ),
    );
    await show();
    await tester.tap(find.text('Submit'));
    await tester.pumpAndSettle();
    busy = false;
    await show();
    await tester.tap(find.byTooltip('Send now'));
    await tester.pumpAndSettle();
    final store = container.read(soloQueueStore('identity/chat'));
    final reopened = SoloQueueStore(
      store.scope,
      prefs,
      () => Uint8List(32),
      store.db,
    );
    addTearDown(reopened.dispose);
    expect(reopened.rows.single['text'], 'Alex waves');
    expect(reopened.rows.single['media'], [
      ['treatment', 'action'],
    ]);
    expect(reopened.rows.single['signed'], event.toJson());
  });

  testWidgets(
    'completion or expired agent activity releases one follow-up at a time',
    (tester) async {
      SharedPreferences.setMockInitialValues({'solo-queue-follow-ups': true});
      final prefs = await SharedPreferences.getInstance();
      final activity = _Activity();
      final container = ProviderContainer(
        overrides: [
          savedPrefsProvider.overrideWithValue(prefs),
          meSyncProvider.overrideWithValue(_Sync()),
          observerRelayProvider.overrideWith(() => activity),
        ],
      );
      addTearDown(container.dispose);
      final origins = <Rect?>[];
      final sent = <String>[];
      final destinations = <String>[];
      var number = 0;
      Future<void> showAgent(String agent) => tester.pumpWidget(
        UncontrolledProviderScope(
          container: container,
          child: MaterialApp(
            theme: ThemeData(platform: TargetPlatform.iOS),
            home: Scaffold(
              body: SoloFollowUps(
                scope: 'identity/chat',
                channelId: 'chat',
                agent: agent,
                connected: true,
                busy: false,
                composer:
                    (submit, [text, queue, onEditChanged, removeEmptyEdit]) =>
                        Column(
                          mainAxisSize: MainAxisSize.min,
                          children: [
                            ?queue,
                            if (text == '' && removeEmptyEdit != null)
                              TextButton(
                                onPressed: removeEmptyEdit,
                                child: const Text('Remove queued message'),
                              ),
                            if (text != null)
                              TextFormField(
                                initialValue: text,
                                onChanged: onEditChanged,
                                onFieldSubmitted: (v) => submit(v, []),
                              )
                            else
                              TextButton(
                                onPressed: () =>
                                    submit('message ${++number}', []),
                                child: const Text('Submit'),
                              ),
                          ],
                        ),
                send: (text, mentions, {mediaTags = const []}) async {
                  origins.add(ComposerSendOrigin.current);
                  ComposerSendOrigin.didInsertLocalMessage();
                  sent.add(text);
                  destinations.add(agent);
                },
              ),
            ),
          ),
        ),
      );
      await showAgent('agent');
      for (var i = 0; i < 3; i++) {
        await tester.tap(find.text('Submit'));
        await tester.pumpAndSettle();
      }
      expect(sent, ['message 1']);
      expect(find.bySemanticsLabel('Queued follow-ups'), findsOneWidget);
      final queue = find.descendant(
        of: find.bySemanticsLabel('Queued follow-ups'),
        matching: find.byType(Scrollable),
      );
      final position = tester.state<ScrollableState>(queue).position;
      expect(position.maxScrollExtent, 0);
      expect(position.physics.shouldAcceptUserOffset(position), isFalse);
      final drag = await tester.startGesture(tester.getCenter(queue));
      await drag.moveBy(const Offset(0, 40));
      await tester.pump();
      expect(position.pixels, 0);
      await drag.up();
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(390, 240);
      addTearDown(tester.view.reset);
      await tester.pumpAndSettle();
      final overflow = tester.state<ScrollableState>(queue).position;
      expect(overflow.maxScrollExtent, greaterThan(0));
      await tester.drag(queue, const Offset(0, -60));
      await tester.pumpAndSettle();
      expect(overflow.pixels, greaterThan(0));
      tester.view.reset();
      await tester.pumpAndSettle();
      activity.complete('other', 1);
      await tester.pumpAndSettle();
      expect(sent, ['message 1']);
      final pill = tester.widget<QueuedFollowUpRow>(
        find.byType(QueuedFollowUpRow).first,
      );
      final expectedOrigin = tester.getRect(find.byKey(pill.surfaceKey!));
      activity.complete('chat', 2);
      await tester.pump();
      await tester.pump();
      expect(find.text('Sending…'), findsNothing);
      final controls = find.descendant(
        of: find.byType(QueuedFollowUpRow).first,
        matching: find.byType(AnimatedOpacity),
      );
      expect(tester.widget<AnimatedOpacity>(controls).opacity, 0);
      await tester.pumpAndSettle();
      expect(sent, ['message 1', 'message 2']);
      expect(origins.last, expectedOrigin);
      await tester.pump(const Duration(seconds: 8));
      await tester.pumpAndSettle();
      expect(sent, ['message 1', 'message 2', 'message 3']);
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);

      activity.start('chat');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('message 4'));
      await tester.pumpAndSettle();
      expect(
        tester.widget<TextFormField>(find.byType(TextFormField)).initialValue,
        'message 4',
      );
      expect(find.text('Editing queued message'), findsNothing);
      expect(find.text('Cancel'), findsNothing);
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);
      await tester.enterText(find.byType(TextFormField), 'Requeued follow-up');
      await tester.testTextInput.receiveAction(TextInputAction.done);
      await tester.pumpAndSettle();
      expect(find.text('Requeued follow-up'), findsOneWidget);
      await tester.tap(find.byTooltip('Queued message options'));
      await tester.pumpAndSettle();
      expect(
        tester.getCenter(find.text('Send now')).dy,
        lessThan(tester.getCenter(find.text('Edit')).dy),
      );
      expect(
        tester.getCenter(find.text('Edit')).dy,
        lessThan(tester.getCenter(find.text('Cancel')).dy),
      );
      await tester.tap(find.text('Edit'));
      await tester.pumpAndSettle();
      activity.complete('chat', 5);
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextFormField), 'Edited follow-up');
      await tester.testTextInput.receiveAction(TextInputAction.done);
      await tester.pumpAndSettle();
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);
      expect(sent.last, 'Edited follow-up');
      activity.start('chat');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Queued message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Cancel'));
      await tester.pumpAndSettle();
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);
      expect(sent.last, 'Edited follow-up');
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await tester.tap(find.byTooltip('Queued message options'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Send now'));
      await tester.pumpAndSettle();
      expect(sent.last, 'message 6');
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      activity.complete('chat', 8, kind: 'turn_liveness');
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 20));
      expect(sent.last, 'message 6');
      await tester.pump(const Duration(seconds: 5));
      await tester.pumpAndSettle();
      expect(sent.last, 'message 7');
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await showAgent('second');
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 8));
      await tester.pumpAndSettle();
      expect(sent.last, 'message 9');
      await tester.tap(find.text('message 8'));
      await tester.pumpAndSettle();
      await tester.enterText(
        find.byType(TextFormField),
        'edited for first agent',
      );
      await tester.testTextInput.receiveAction(TextInputAction.done);
      await tester.pumpAndSettle();
      await tester.pump(const Duration(seconds: 8));
      await tester.pumpAndSettle();
      expect(sent.last, 'message 9');
      expect(find.text('edited for first agent'), findsOneWidget);
      await showAgent('agent');
      activity.complete('chat', 10);
      await tester.pumpAndSettle();
      expect(sent.last, 'edited for first agent');
      expect(destinations.last, 'agent');
      await tester.tap(find.text('Submit'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('message 10'));
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextFormField), '');
      await tester.pumpAndSettle();
      await tester.tap(find.text('Remove queued message'));
      await tester.pumpAndSettle();
      expect(find.text('Submit'), findsOneWidget);
      expect(find.bySemanticsLabel('Queued follow-ups'), findsNothing);
      expect(sent.last, 'edited for first agent');
      await prefs.setBool('solo-queue-follow-ups', false);
      container.invalidate(followUpBehavior);
      await tester.pumpAndSettle();
      final pendingSubmit = tester
          .widget<TextButton>(find.widgetWithText(TextButton, 'Submit'))
          .onPressed!;
      await showAgent('second');
      pendingSubmit();
      await tester.pumpAndSettle();
      expect(sent.last, 'message 11');
      expect(destinations.last, 'agent');
    },
  );
}
