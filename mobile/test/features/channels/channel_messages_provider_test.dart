import 'dart:async';
import 'package:buzz/features/channels/me/me_messages_provider.dart';
import 'dart:collection';
import 'dart:convert';
import 'dart:io';

import 'package:fake_async/fake_async.dart';
import 'package:flutter_test/flutter_test.dart' hide test;
import 'package:flutter_test/flutter_test.dart' as flutter_test show test;
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:buzz/features/channels/channel_messages_provider.dart';
import 'package:buzz/features/channels/channel_timeline_projection.dart';
import 'package:buzz/features/channels/pending_local_messages_provider.dart';
import 'package:buzz/features/channels/saved_channel_page.dart';
import 'package:buzz/features/channels/thread_replies_provider.dart';
import 'package:buzz/features/channels/timeline_message.dart';
import 'package:buzz/shared/channels/saved_message_store.dart';
import 'package:buzz/shared/crypto/event_signing.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/relay/relay.dart';

import '../../helpers/thread_ids.dart';

/// Every test in this file runs on virtual time, so retry backoff and refresh
/// timers fire in their real order without waiting on the wall clock. Work
/// outside the fake zone, such as an isolate, fails the test instead of hanging.
void test(String description, Future<void> Function() body) {
  flutter_test.test(description, () {
    fakeAsync((clock) {
      var done = false;
      Object? error;
      StackTrace? stack;
      body().then(
        (_) => done = true,
        onError: (Object e, StackTrace s) {
          error = e;
          stack = s;
          done = true;
        },
      );
      clock.flushMicrotasks();
      while (!done) {
        if (clock.pendingTimers.isEmpty) {
          throw StateError('Test is waiting on work outside fake time');
        }
        clock.elapse(const Duration(milliseconds: 1));
      }
      if (error != null) Error.throwWithStackTrace(error!, stack!);
    });
  });
}

void main() {
  group('coalesced live batches', () {
    test(
      'WebSocket fallback deleting the only reply drops the footer',
      () async {
        final relay = _RecordingRelaySessionNotifier();
        final container = _buildContainer(relay);
        addTearDown(container.dispose);
        final provider = channelMessagesProvider(_channelId);
        container.listen(provider, (_, _) {});
        await relay.subscribed;
        relay.completeHistory([_event(id: threadIdRoot, createdAt: 10)]);
        await _pumpEventQueue();
        final notifier = container.read(provider.notifier);
        final reply = _event(
          id: threadIdReplyZero,
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [reply]);
        expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 1);

        relay.emit(
          NostrEvent(
            id: 'deletion',
            pubkey: 'alice',
            createdAt: 25,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', threadIdReplyZero],
            ],
            sig: '',
            content: '',
          ),
        );
        await Future<void>.microtask(() {});

        final entries = buildMainTimelineEntries(
          formatTimeline(container.read(provider).value!),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary?.replyCount, isNull);
        expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 0);
      },
    );

    test(
      'WebSocket fallback recounts a same-batch summary over a stale reply',
      () async {
        final oldReply = _event(
          id: indexedThreadId('stale-reply'),
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final newReply = _event(
          id: indexedThreadId('fresh-reply'),
          createdAt: 30,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            Exception('Channel-window read unavailable'),
            <NostrEvent>[newReply],
          ],
          historyResults: [
            [_event(id: threadIdRoot, createdAt: 10)],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        final messages = channelMessagesProvider(_channelId);
        final projection = channelTimelineProjectionProvider((
          channelId: _channelId,
          personal: false,
          allowPreview: false,
        ));
        container.listen(projection, (_, _) {});
        await _pumpEventQueue();
        session.emit(oldReply);
        await _pumpEventQueue();

        // The old reply was deleted out of band. The next summary describes
        // only the new reply and arrives in the same flush as it.
        session.emit(newReply);
        session.emit(
          _summary(rootId: threadIdRoot, replyCount: 1, createdAt: 31),
        );
        await Future<void>.delayed(const Duration(milliseconds: 300));
        await _pumpEventQueue();

        final timeline = container.read(projection);
        final entry = buildMainTimelineEntries(
          formatTimeline(timeline.messages.value!),
          relaySummaries: timeline.summaries,
        ).singleWhere((entry) => entry.message.id == threadIdRoot);
        final recounts = session.queryFilters
            .where((filter) => filter.extensions.containsKey('depth_limit'))
            .length;
        expect((entry.summary?.replyCount, recounts), (1, 1));
        expect(
          container.read(messages.notifier).cachedThreadReplyIds(threadIdRoot),
          {newReply.id},
        );
      },
    );

    test(
      'a broadcast reply and both summaries in one window batch recount once',
      () async {
        final broadcast = _event(
          id: threadIdBroadcast,
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'root'],
            ['e', threadIdRoot, '', 'reply'],
            ['broadcast', '1'],
          ],
        );
        final relay = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            [broadcast],
          ],
        );
        final container = _buildContainer(relay);
        addTearDown(container.dispose);
        final provider = channelMessagesProvider(_channelId);
        container.listen(provider, (_, _) {});
        await _pumpEventQueue();

        relay.emit(broadcast);
        relay.emit(
          _summary(
            rootId: threadIdBroadcast,
            replyCount: 1,
            descendantCount: 0,
            createdAt: 24,
          ),
        );
        relay.emit(
          _summary(
            rootId: threadIdRoot,
            replyCount: 1,
            descendantCount: 1,
            createdAt: 25,
          ),
        );
        await Future<void>.delayed(const Duration(milliseconds: 350));

        final notifier = container.read(provider.notifier);
        final entries = buildMainTimelineEntries(
          formatTimeline(container.read(provider).value!),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((entry) => entry.message.id == threadIdBroadcast)
              .summary
              ?.replyCount,
          isNull,
        );
        expect(
          relay.queryFilters.where(
            (filter) => filter.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );

    test(
      'an eviction at the channel cap keeps another root\'s footer',
      () async {
        final roots = [for (var i = 0; i < 10; i++) indexedThreadId('root-$i')];
        final relay = _RecordingRelaySessionNotifier(
          queryResults: [
            [for (final id in roots) _event(id: id, createdAt: 10), _bounds()],
          ],
        );
        final container = _buildContainer(relay);
        addTearDown(container.dispose);
        final provider = channelMessagesProvider(_channelId);
        final projection = channelTimelineProjectionProvider((
          channelId: _channelId,
          personal: false,
          allowPreview: false,
        ));
        container.listen(projection, (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(provider.notifier);
        NostrEvent reply(int i, int root) => _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: [
            ['e', roots[root], '', 'reply'],
          ],
        );
        notifier.cacheConfirmedThreadReplies([
          reply(0, 0),
          for (var i = 1; i < 2048; i++) reply(i, 1 + (i % 9)),
        ]);
        int? footer() {
          final data = container.read(projection);
          return buildMainTimelineEntries(
                formatTimeline(data.messages.value!),
                relaySummaries: data.summaries,
              )
              .singleWhere((entry) => entry.message.id == roots[0])
              .summary
              ?.replyCount;
        }

        expect(footer(), 1);
        relay.emit(reply(2048, 1));
        await Future<void>.microtask(() {});

        expect(notifier.cachedThreadReplyIds(roots[0]), isEmpty);
        expect(notifier.threadSummaries[roots[0]]?.replyCount, 1);
        expect(footer(), 1);
      },
    );

    test(
      'an own reply reaching the per-thread cap publishes its lower bound',
      () async {
        final relay = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          ],
        );
        final container = _buildContainer(relay);
        addTearDown(container.dispose);
        final provider = channelMessagesProvider(_channelId);
        final projection = channelTimelineProjectionProvider((
          channelId: _channelId,
          personal: false,
          allowPreview: false,
        ));
        container.listen(projection, (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(provider.notifier);
        NostrEvent reply(int i) => _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        notifier.cacheConfirmedThreadReplies([
          for (var i = 0; i < 255; i++) reply(i),
        ]);
        expect(
          container.read(projection).summaries[threadIdRoot]?.isLowerBound ??
              false,
          isFalse,
        );

        final mine = reply(255);
        notifier.addLocalMessage(mine);
        notifier.completeLocalMessage(mine.id);

        expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isTrue);
        expect(
          container.read(projection).summaries[threadIdRoot]?.isLowerBound,
          isTrue,
        );
      },
    );
  });

  testWidgets('preview starts its read after one connected grace period', (
    tester,
  ) async {
    const scope = (communityId: 'preview-delay', pubkey: 'viewer');
    final pendingHistory = Completer<List<NostrEvent>>();
    final relay = _RecordingRelaySessionNotifier(
      queryResults: [pendingHistory.future],
    );
    var cacheOperations = 0;
    final store = SavedMessageStore(
      root: () async {
        cacheOperations++;
        return null;
      },
      diagnostics: const NoopDiagnosticReporter(),
    );
    final container = ProviderContainer(
      overrides: [
        relaySessionProvider.overrideWith(() => relay),
        savedMessageScopeProvider.overrideWithValue(scope),
        savedMessageStoreProvider.overrideWithValue(store),
      ],
    );
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await tester.idle();
    await relay.subscribed;
    final preview = savedChannelPreviewProvider(_channelId);
    container.listen(preview, (_, _) {});

    await tester.pump(const Duration(milliseconds: 150));
    expect(cacheOperations, 0);
    relay.emit(
      NostrEvent(
        id: 'preview-delay-edit',
        pubkey: 'author',
        kind: EventKind.streamMessageEdit,
        createdAt: 1,
        tags: const [
          ['h', _channelId],
          ['e', 'target'],
        ],
        content: 'Edited text',
        sig: '',
      ),
    );
    await tester.idle();
    expect(cacheOperations, 1);
    await tester.pump(const Duration(milliseconds: 100));
    expect(cacheOperations, 2);
    expect(await container.read(preview.future), isNull);
  });

  testWidgets('the saved page write waits for a frame', (tester) async {
    final container = ProviderContainer(
      overrides: [
        savedMessageRootProvider.overrideWith(
          (ref) async => Directory.systemTemp,
        ),
      ],
    );
    addTearDown(container.dispose);
    var writing = false;
    final store = SavedMessageStore(
      root: () async {
        writing = true;
        return null;
      },
      diagnostics: const NoopDiagnosticReporter(),
    );
    final ticket = store.capture(
      (communityId: 'frame-test', pubkey: 'viewer'),
      (channelId: _channelId, rootId: ''),
    );
    final save = Provider(
      (ref) => saveMessagePage(ref, store, ticket, [], isCurrent: () => true),
    );

    final saved = container.read(save);
    await tester.idle();
    expect(writing, isFalse);
    await tester.pump();
    await saved;
    expect(writing, isTrue);
  });

  flutter_test.test('relay access refusal purges the saved channel', () async {
    const scope = (
      communityId: 'cache-test-community',
      pubkey: 'cache-test-user',
    );
    const page = (channelId: _channelId, rootId: '');
    final root = await Directory.systemTemp.createTemp('buzz-access-cache');
    addTearDown(() => root.delete(recursive: true));
    final denial = RelayException(
      403,
      '{"error":"restricted: not a channel member"}',
    );
    final relay = _RecordingRelaySessionNotifier(queryResults: [denial]);
    final container = ProviderContainer(
      overrides: [
        relaySessionProvider.overrideWith(() => relay),
        savedMessageRootProvider.overrideWith((ref) async => root),
        savedMessageScopeProvider.overrideWithValue(scope),
      ],
    );
    addTearDown(container.dispose);
    final store = container.read(savedMessageStoreProvider);
    final ticket = store.capture(scope, page);
    final event = NostrEvent.fromJson(
      signNostrEvent(
        secretKey:
            '0000000000000000000000000000000000000000000000000000000000000001',
        kind: EventKind.streamMessage,
        content: 'Previously accessible',
        tags: [
          ['h', _channelId],
        ],
      ).toMap(),
    );
    await store.save(ticket, [event], relayAuthor: null);
    expect(await store.read(ticket), [event]);
    final refused = Completer<void>();
    container.listen(channelMessagesProvider(_channelId), (_, state) {
      if (state.error == denial && !refused.isCompleted) refused.complete();
    });
    await refused.future;
    expect(await store.read(store.capture(scope, page)), isNull);
    expect(relay.historyFilters, isEmpty);
  });

  flutter_test.test(
    'live revocation rechecks history before purging the saved page',
    () async {
      const scope = (
        communityId: 'cache-test-community',
        pubkey: 'cache-test-user',
      );
      const page = (channelId: _channelId, rootId: '');
      final root = await Directory.systemTemp.createTemp(
        'buzz-live-revocation',
      );
      addTearDown(() => root.delete(recursive: true));
      final event = NostrEvent.fromJson(
        signNostrEvent(
          secretKey:
              '0000000000000000000000000000000000000000000000000000000000000001',
          kind: EventKind.streamMessage,
          content: 'Private history',
          tags: [
            ['h', _channelId],
          ],
        ).toMap(),
      );
      final lateHistory = Completer<List<NostrEvent>>();
      final relay = _RecordingRelaySessionNotifier(
        queryResults: [
          [event, _bounds()],
          RelayException(403, 'authorization denied\n'),
          lateHistory.future,
          [event, _bounds()],
          const <NostrEvent>[],
        ],
      );
      ProviderContainer open(
        _RecordingRelaySessionNotifier session, {
        Future<Directory>? blockedRoot,
      }) {
        final container = ProviderContainer(
          overrides: [
            relaySessionProvider.overrideWith(() => session),
            savedMessageRootProvider.overrideWith(
              (ref) async => blockedRoot == null ? root : await blockedRoot,
            ),
            savedMessageScopeProvider.overrideWithValue(scope),
          ],
        );
        addTearDown(container.dispose);
        return container;
      }

      final online = open(relay);
      final store = online.read(savedMessageStoreProvider);
      final ticket = store.capture(scope, page);
      await store.save(ticket, [event], relayAuthor: null);
      final messages = channelMessagesProvider(_channelId);
      online.listen(messages, (_, _) {});
      await _pumpEventQueue();
      expect(online.read(messages).value, [event]);

      relay.closeLive('restricted: authorization denied');
      await _pumpEventQueue();
      expect(online.read(messages).value, [event]);
      expect(store.isCurrent(ticket), isTrue);
      expect(await store.read(ticket), [event]);

      relay.historyError = Exception('restricted: authorization denied');
      relay.setConnected(false);
      await _pumpEventQueue();
      relay.setConnected(true);
      await _pumpEventQueue();
      expect(relay.queryFilters, hasLength(2));
      expect(online.read(messages).value, [event]);
      expect(store.isCurrent(ticket), isTrue);
      expect(await store.read(ticket), [event]);

      relay.setConnected(false);
      await _pumpEventQueue();
      relay.setConnected(true);
      await _pumpEventQueue();
      relay.closeLive('restricted: channel access revoked');
      lateHistory.complete([_event(id: 'stale', createdAt: 10), _bounds()]);
      await _pumpEventQueue();
      final afterArchive = await store.read(store.capture(scope, page));
      expect(relay.queryFilters, hasLength(4));
      expect(online.read(messages).value, [event]);
      expect(afterArchive, [event]);

      final gate = Completer<Directory>();
      final pausedRelay = _RecordingRelaySessionNotifier();
      final paused = open(pausedRelay, blockedRoot: gate.future);
      paused.read(relaySessionProvider);
      pausedRelay.setConnected(false);
      final preview = savedChannelPreviewProvider(_channelId);
      final projection = channelTimelineProjectionProvider((
        channelId: _channelId,
        personal: false,
        allowPreview: true,
      ));
      final listener = paused.listen(projection, (_, _) {});
      final pendingPreview = paused.read(preview.future);
      listener.pause();
      gate.complete(root);
      final saved = await pendingPreview;
      listener.resume();
      expect(saved?.events, [event]);
      expect(paused.read(projection).messages.value, [event]);
      expect(pausedRelay.queryFilters, isEmpty);
      listener.close();

      // The same live CLOSED can signal actual membership loss. The window
      // returns no bounds and the history request explicitly refuses access.
      relay.historyError = Exception('restricted: not a channel member');
      relay.closeLive('restricted: channel access revoked');
      await _pumpEventQueue();
      expect(relay.queryFilters, hasLength(5));
      expect(isRelayAccessDenied(online.read(messages).error!), isTrue);
      expect(online.read(messages).value, isNull);
      expect(store.isCurrent(ticket), isFalse);
      expect(await store.read(store.capture(scope, page)), isNull);

      final offlineRelay = _RecordingRelaySessionNotifier();
      final offline = open(offlineRelay);
      offline.read(relaySessionProvider);
      offlineRelay.setConnected(false);
      offline.listen(preview, (_, _) {});
      expect(await offline.read(preview.future), isNull);
    },
  );

  for (final mutation in ['delete', 'edit', 'unreact']) {
    flutter_test.test('offline page after live $mutation', () async {
      const scope = (
        communityId: 'cache-test-community',
        pubkey: 'cache-test-user',
      );
      const page = (channelId: _channelId, rootId: '');
      final root = await Directory.systemTemp.createTemp('buzz-live-cache');
      addTearDown(() => root.delete(recursive: true));
      final query = Completer<List<NostrEvent>>();
      final relay = _RecordingRelaySessionNotifier(
        queryResults: [query.future],
      );
      ProviderContainer makeContainer(_RecordingRelaySessionNotifier session) {
        final container = ProviderContainer(
          overrides: [
            relaySessionProvider.overrideWith(() => session),
            savedMessageRootProvider.overrideWith((ref) async => root),
            savedMessageScopeProvider.overrideWithValue(scope),
          ],
        );
        addTearDown(container.dispose);
        return container;
      }

      final online = makeContainer(relay);
      final store = online.read(savedMessageStoreProvider);
      NostrEvent signed(
        int kind,
        String content, {
        String? target,
      }) => NostrEvent.fromJson(
        signNostrEvent(
          secretKey:
              '0000000000000000000000000000000000000000000000000000000000000001',
          kind: kind,
          content: content,
          tags: [
            ['h', _channelId],
            if (target != null) ['e', target],
          ],
        ).toMap(),
      );
      final event = signed(EventKind.streamMessage, 'Original message');
      final untouched = signed(EventKind.streamMessage, 'Another message');
      final reaction = signed(EventKind.reaction, '+', target: event.id);
      final unreact = mutation == 'unreact';
      final oldPage = [event, untouched, if (unreact) reaction];
      final expected = [untouched, if (unreact) event];
      final ticket = store.capture(scope, page);
      await store.save(ticket, oldPage, relayAuthor: null);
      expect(await store.read(ticket), oldPage);
      final messages = channelMessagesProvider(_channelId);
      online.listen(messages, (_, _) {});
      await relay.subscribed;
      final preview = savedChannelPreviewProvider(_channelId);
      online.listen(preview, (_, _) {});
      expect(
        (await online.read(preview.future))?.events,
        unorderedEquals(oldPage),
      );

      final live = signed(EventKind.streamMessage, 'New live message');
      relay.emit(live);
      await Future<void>.microtask(() {});
      expect(online.read(messages).value, contains(live));
      expect(online.read(messages.notifier).hasLoadedHistory, isFalse);
      expect(online.read(preview).value?.events, unorderedEquals(oldPage));
      relay.emit(
        NostrEvent(
          id: 'live-mutation',
          pubkey: event.pubkey,
          kind: mutation == 'edit'
              ? EventKind.streamMessageEdit
              : EventKind.deletion,
          createdAt: event.createdAt + 1,
          tags: [
            if (!unreact) ['h', _channelId],
            ['e', unreact ? reaction.id : event.id],
          ],
          content: mutation == 'edit' ? 'Edited message' : '',
          sig: '',
        ),
      );
      await Future<void>.microtask(() {});
      final projection = online.read(
        channelTimelineProjectionProvider((
          channelId: _channelId,
          personal: false,
          allowPreview: true,
        )),
      );
      expect(projection.relayHistoryReady, isFalse);
      expect(
        formatTimeline(
          projection.messages.requireValue,
        ).map((row) => row.content),
        unorderedEquals([
          untouched.content,
          live.content,
          if (mutation == 'edit') 'Edited message',
          if (unreact) event.content,
        ]),
      );

      // An initial relay query already in flight cannot restore the old page.
      query.complete([...oldPage, _bounds()]);
      await _pumpEventQueue();
      expect(store.isCurrent(ticket), isFalse);
      expect(
        await store.read(store.capture(scope, page)),
        unorderedEquals(expected),
      );

      final offlineRelay = _RecordingRelaySessionNotifier();
      final offline = makeContainer(offlineRelay);
      offline.read(relaySessionProvider);
      offlineRelay.setConnected(false);
      offline.listen(messages, (_, _) {});
      offline.listen(preview, (_, _) {});
      expect(
        (await offline.read(preview.future))?.events,
        unorderedEquals(expected),
      );
      expect(offlineRelay.queryFilters, isEmpty);
    });
  }

  test(
    'window access denial cannot be masked by a transient WS fallback',
    () async {
      final denial = RelayException(403, 'restricted: not a channel member');
      final relay = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'private-transcript', createdAt: 10), _bounds()],
          denial,
        ],
      );
      final container = _buildContainer(relay);
      addTearDown(container.dispose);
      final provider = channelMessagesProvider(_channelId);
      container.listen(provider, (_, _) {});
      await _pumpEventQueue();
      expect(
        container.read(provider).requireValue.single.id,
        'private-transcript',
      );
      relay.historyError = Exception('connection reset');
      relay.setConnected(false);
      await _pumpEventQueue();
      relay.setConnected(true);
      await _pumpEventQueue();
      expect(container.read(provider).error, same(denial));
      expect(container.read(provider).value, isNull);
      expect(relay.historyFilters, isEmpty);
    },
  );

  test(
    'Solo notification target does not skip the intervening history',
    () async {
      final relay = _CursorRelay();
      final container = _buildContainer(relay);
      addTearDown(container.dispose);
      container.read(meMessagesProvider(_channelId));
      await relay.subscribed;
      await _pumpEventQueue();
      final notifier = container.read(meMessagesProvider(_channelId).notifier);
      await notifier.loadEventsById(['older']);
      expect(
        container.read(meMessagesProvider(_channelId)).value!.first.id,
        'older',
      );
      // The flat timeline reads legacy history: the target sits above the
      // unloaded pages until paging reaches it.
      expect(notifier.isDetachedTarget('older'), isTrue);
      expect(await notifier.fetchOlder(), isTrue);
      expect(await notifier.fetchOlder(), isTrue);
      expect(notifier.isDetachedTarget('older'), isFalse);
      expect(await notifier.fetchOlder(), isFalse);
      expect(container.read(meMessagesProvider(_channelId)).value!.length, 351);
    },
  );
  test('Solo paginates through more than 100 equal-second events', () async {
    final relay = _CursorRelay();
    final container = _buildContainer(relay);
    addTearDown(container.dispose);
    container.read(meMessagesProvider(_channelId));
    await relay.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(meMessagesProvider(_channelId).notifier);
    expect(await notifier.fetchOlder(), isTrue);
    expect(await notifier.fetchOlder(), isTrue);
    expect(await notifier.fetchOlder(), isFalse);
    final events = container.read(meMessagesProvider(_channelId)).value!;
    expect(events.length, 351);
    expect(events.first.id, 'older');
    expect(events.map((e) => e.id).toSet().length, 351);
  });
  test(
    'Me reads channel replies without the top-level window filter',
    () async {
      final relay = _RecordingRelaySessionNotifier(
        historyResults: [
          [_event(id: 'history', createdAt: 10)],
        ],
      );
      final container = _buildContainer(relay);
      addTearDown(container.dispose);
      container.read(meMessagesProvider(_channelId));
      await relay.subscribed;
      await _pumpEventQueue();
      expect(relay.queryFilters, isEmpty);
      expect(relay.historyFilters.single.extensions['top_level'], isNot(true));
      expect(
        container.read(meMessagesProvider(_channelId)).value!.map((e) => e.id),
        ['history'],
      );
    },
  );

  test('live window without deep links does not rescan flattened ids', () async {
    var historyIdReads = 0;
    final history = _IdReadTrackingEvent(
      _event(id: 'history', createdAt: 10),
      onIdRead: () => historyIdReads++,
    );
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [history, _bounds()],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    historyIdReads = 0;
    relaySession.emit(_event(id: 'live', createdAt: 20));
    await Future<void>.microtask(() {});

    // One read checks page membership; one builds the flattened window. The
    // distinct timestamps need no id tie-break when sorting. A redundant
    // deep-link merge would read the historical id a third time to build its
    // dedup set. Allow fewer reads if either required pass is optimized later.
    expect(historyIdReads, lessThanOrEqualTo(2));
    expect(
      container.read(channelMessagesProvider(_channelId)).value!.length,
      2,
    );
  });

  for (final retainDeepLink in [false, true]) {
    test(
      'live window keeps chronological order with retained deep link: $retainDeepLink',
      () async {
        final relaySession = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: 'newer-history', createdAt: 20),
              _event(id: 'older-history', createdAt: 10),
              _bounds(),
            ],
          ],
        );
        final container = _buildContainer(relaySession);
        addTearDown(container.dispose);
        container.read(channelMessagesProvider(_channelId));
        await relaySession.subscribed;
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        if (retainDeepLink) {
          final load = notifier.loadEventsById(['deep-link']);
          relaySession.completeTargetHistory([
            _event(id: 'deep-link', createdAt: 5),
          ]);
          await load;
        }

        // Older live rows must insert in order, including the descending-id
        // tie-break within a second, on both sides of the deep-link fast path.
        relaySession.emit(_event(id: 'a-live', createdAt: 15));
        relaySession.emit(_event(id: 'z-live', createdAt: 15));
        await Future<void>.microtask(() {});
        expect(
          container
              .read(channelMessagesProvider(_channelId))
              .value!
              .map((event) => event.id),
          [
            if (retainDeepLink) 'deep-link',
            'older-history',
            'z-live',
            'a-live',
            'newer-history',
          ],
        );

        if (retainDeepLink) {
          notifier.releaseDeepLinkEvents(['deep-link']);
          relaySession.emit(_event(id: 'newest-live', createdAt: 30));
          await Future<void>.microtask(() {});
          expect(
            container
                .read(channelMessagesProvider(_channelId))
                .value!
                .map((event) => event.id),
            [
              'older-history',
              'z-live',
              'a-live',
              'newer-history',
              'newest-live',
            ],
          );
        }
      },
    );
  }

  test(
    'keeps live events that arrive while initial history is loading',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;

      relaySession.emit(_event(id: 'live', createdAt: 20));
      await _pumpEventQueue();

      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['live'],
      );

      relaySession.completeHistory([_event(id: 'history', createdAt: 10)]);
      await _pumpEventQueue();

      final messages = container
          .read(channelMessagesProvider(_channelId))
          .value!;
      expect(messages.map((event) => event.id), ['history', 'live']);
      expect(relaySession.operations, ['subscribe', 'query', 'fetch']);
      expect(relaySession.liveFilters.single.kinds, [
        ...EventKind.channelEventKinds,
        EventKind.channelThreadSummary,
      ]);
      expect(relaySession.liveFilters.single.tags['#h'], [_channelId]);
      expect(relaySession.liveFilters.single.limit, 200);
      expect(
        relaySession.queryFilters.first.kinds,
        EventKind.channelWindowPageKinds,
      );
      expect(relaySession.queryFilters.first.tags['#h'], [_channelId]);
      expect(relaySession.queryFilters.first.extensions['top_level'], isTrue);
      expect(
        relaySession.historyFilters.first.kinds,
        EventKind.channelEventKinds,
      );
      expect(relaySession.historyFilters.first.tags['#h'], [_channelId]);
    },
  );

  test(
    'initial window hydration preserves equal-second live message order',
    () async {
      final window = Completer<List<NostrEvent>>();
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [window.future],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;

      relaySession.emit(_event(id: 'z-live', createdAt: 20));
      relaySession.emit(_event(id: 'a-live', createdAt: 20));
      await _pumpEventQueue();
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['z-live', 'a-live'],
      );

      window.complete([_bounds()]);
      await _pumpEventQueue();
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['z-live', 'a-live'],
      );
    },
  );

  test(
    'websocket fallback uses desktop channel order for equal-second history',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      relaySession.completeHistory([
        _event(id: 'a-history', createdAt: 10),
        _event(id: 'z-history', createdAt: 10),
      ]);
      await _pumpEventQueue();

      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['z-history', 'a-history'],
      );
    },
  );

  test(
    'buffers a live thread summary until the initial window is installed',
    () async {
      final window = Completer<List<NostrEvent>>();
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [window.future],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );

      relaySession.emit(_summary(rootId: threadIdRoot, replyCount: 2));
      await _pumpEventQueue();
      expect(
        container.read(channelMessagesProvider(_channelId)).isLoading,
        isTrue,
      );

      window.complete([
        _event(id: threadIdRoot, createdAt: 10),
        _summary(rootId: threadIdRoot, replyCount: 1, createdAt: 10),
        _bounds(),
      ]);
      await _pumpEventQueue();

      expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 2);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        [threadIdRoot],
      );
    },
  );

  test('a burst of joins does not hold channel messages back', () async {
    const id = _paddedId;
    const notice = _joinNotice;
    String cursorKey(int createdAt, String eventId) =>
        '${_channelId.toLowerCase()}:$createdAt:$eventId';
    // A full notice page, all newer than every message.
    final burst = [
      for (var i = 0; i < NostrFilters.channelNoticePageSize; i++)
        notice(id('b${i.toString().padLeft(3, '0')}'), 600 - i),
    ];
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: id('a100'), createdAt: 100),
          _event(id: id('a50'), createdAt: 50),
          _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: id('a50')),
        ],
        [
          _event(id: id('a30'), createdAt: 30),
          _bounds(
            hasMore: true,
            cursorCreatedAt: 30,
            cursorId: id('a30'),
            dTag: cursorKey(50, id('a50')),
          ),
        ],
        [
          _event(id: id('a10'), createdAt: 10),
          _bounds(dTag: cursorKey(30, id('a30'))),
        ],
      ],
    );
    relaySession.noticeResults.addAll([
      Exception('notices unavailable'),
      burst,
      // Also full: it ends below the oldest loaded message.
      [
        notice(id('n70'), 70),
        for (var i = 0; i < NostrFilters.channelNoticePageSize - 2; i++)
          notice(id('c${i.toString().padLeft(3, '0')}'), 25),
        notice(id('n20'), 20),
      ],
    ]);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    List<String> shown() => container
        .read(channelMessagesProvider(_channelId))
        .value!
        .map((event) => event.id)
        .toList();

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    // The page leaves notices to their own read, so it is all messages.
    final page = relaySession.queryFilters.single;
    expect(page.kinds, isNot(contains(EventKind.systemMessage)));
    expect(page.limit, 50);
    // A failed notice read leaves the messages showing.
    expect(relaySession.noticeFilters, hasLength(1));
    expect(
      relaySession.noticeFilters.single.limit,
      NostrFilters.channelNoticePageSize,
    );
    expect(relaySession.noticeFilters.single.authors, isNull);
    expect(container.read(channelMessagesProvider(_channelId)).hasError, false);
    expect(shown(), [id('a50'), id('a100')]);

    // The next page read retries the notices from the newest, and reads
    // them down to the oldest loaded message.
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(await notifier.fetchOlder(), isTrue);
    await _pumpEventQueue();
    expect(relaySession.noticeFilters, hasLength(3));
    expect(relaySession.noticeFilters[1].until, isNull);
    expect(relaySession.noticeFilters[2].until, 101);
    expect(relaySession.noticeFilters[2].extensions['before_id'], id('b499'));
    expect(relaySession.noticeFilters[2].tags['#h'], [_channelId]);
    // Notices below the oldest loaded message wait for its page.
    expect(shown(), [
      id('a30'),
      id('a50'),
      id('n70'),
      id('a100'),
      ...burst.reversed.map((event) => event.id),
    ]);

    // The last page shows the rest, and the descent reads on to the start.
    expect(await notifier.fetchOlder(), isTrue);
    await _pumpEventQueue();
    expect(relaySession.noticeFilters, hasLength(4));
    expect(relaySession.noticeFilters[3].until, 20);
    expect(shown().take(2), [id('a10'), id('n20')]);
    expect(shown(), hasLength(4 + 2 * NostrFilters.channelNoticePageSize));
  });

  test('same-second notices follow the oldest loaded message', () async {
    const id = _paddedId;
    const notice = _joinNotice;
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: id('m500'), createdAt: 50),
          _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: id('m500')),
        ],
        [
          _event(id: id('a10'), createdAt: 10),
          _bounds(dTag: '${_channelId.toLowerCase()}:50:${id('m500')}'),
        ],
      ],
    );
    final newer = [
      for (var i = 0; i < NostrFilters.channelNoticePageSize - 1; i++)
        notice(id('m${i.toString().padLeft(3, '0')}'), 50),
    ];
    relaySession.noticeResults.addAll([
      // Full, and ends in the same second as the oldest message, before it.
      [
        for (var i = 0; i < NostrFilters.channelNoticePageSize - 1; i++)
          notice(id('b${i.toString().padLeft(3, '0')}'), 600 - i),
        notice(id('l000'), 50),
      ],
      // Full, and ends in that second after it.
      [...newer, notice(id('n000'), 50)],
    ]);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    List<String> shown() => container
        .read(channelMessagesProvider(_channelId))
        .value!
        .map((event) => event.id)
        .toList();

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    // The descent continues past a same-second cursor before the message,
    // and stops at one after it.
    expect(relaySession.noticeFilters, hasLength(2));
    expect(relaySession.noticeFilters[1].until, 50);
    expect(relaySession.noticeFilters[1].extensions['before_id'], id('l000'));
    expect(shown(), contains(id('l000')));
    expect(shown(), containsAll(newer.map((event) => event.id)));
    expect(shown(), isNot(contains(id('n000'))));

    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(await notifier.fetchOlder(), isTrue);
    await _pumpEventQueue();
    expect(relaySession.noticeFilters, hasLength(3));
    expect(relaySession.noticeFilters[2].extensions['before_id'], id('n000'));
    expect(shown(), contains(id('n000')));
  });

  test('notices read apart keep their reactions', () async {
    const id = _paddedId;
    final joinedId = id('20');
    NostrEvent aux(
      String id,
      int kind,
      String target, {
      String content = '',
      bool inChannel = true,
    }) => NostrEvent(
      id: id,
      pubkey: 'bob',
      createdAt: 30,
      kind: kind,
      tags: [
        if (inChannel) ['h', _channelId],
        ['e', target],
      ],
      content: content,
      sig: 'sig',
    );
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: id('10'), createdAt: 50),
          _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: id('10')),
        ],
        [
          _event(id: id('30'), createdAt: 50),
          _bounds(dTag: '${_channelId.toLowerCase()}:50:${id('10')}'),
        ],
      ],
    );
    relaySession.noticeResults.addAll([
      [_joinNotice(joinedId, 50)],
      [_joinNotice(joinedId, 50)],
    ]);
    relaySession.auxEvents.addAll([
      aux('kept', EventKind.reaction, joinedId, content: '👍'),
      aux('removed', EventKind.reaction, joinedId, content: '🎉'),
      aux('unreacted', EventKind.reaction, joinedId, content: '👀'),
      aux('removal', EventKind.deletion, 'removed'),
      aux('channel-less', EventKind.deletion, 'unreacted', inChannel: false),
    ]);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    // The reactions the page would have carried, then their deletions: each
    // read in the channel, and for deletions with no channel.
    final reads = relaySession.auxFilters;
    expect(
      [for (final read in reads) read.tags['#h']],
      [
        [_channelId],
        null,
        [_channelId],
        null,
      ],
    );
    expect(reads[0].tags['#e'], [joinedId]);
    expect(
      reads[2].tags['#e'],
      unorderedEquals(['kept', 'removed', 'unreacted']),
    );
    for (final read in reads.skip(1)) {
      expect(read.kinds, isNot(contains(EventKind.reaction)));
    }
    // The notice is cached below the current same-second message floor.
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .requireValue
          .where((event) => event.id == joinedId),
      isEmpty,
    );
    relaySession.emit(aux('live', EventKind.reaction, joinedId, content: '🔥'));
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(await notifier.fetchOlder(), isTrue);
    await _pumpEventQueue();
    expect(
      reads,
      hasLength(4),
      reason: 'cached notices need no auxiliary reread',
    );
    final joined = formatTimeline(
      container.read(channelMessagesProvider(_channelId)).value!,
    ).singleWhere((message) => message.id == joinedId);
    expect(
      joined.reactions.map((reaction) => reaction.emoji),
      unorderedEquals(['👍', '🔥']),
    );
    relaySession.emit(aux('live-removal', EventKind.deletion, 'kept'));
    await _pumpEventQueue();
    expect(
      formatTimeline(
            container.read(channelMessagesProvider(_channelId)).requireValue,
          )
          .singleWhere((message) => message.id == joinedId)
          .reactions
          .map((reaction) => reaction.emoji),
      ['🔥'],
    );
  });

  test('notice reactions are read past one page', () async {
    final reactions = [
      for (var i = 0; i <= NostrFilters.channelAuxLimit; i++)
        NostrEvent(
          id: _paddedId('r${i.toString().padLeft(4, '0')}'),
          // The last one is the oldest, and it is mine.
          pubkey: i == NostrFilters.channelAuxLimit ? 'me' : 'user-$i',
          createdAt: 2000 - i,
          kind: EventKind.reaction,
          tags: const [
            ['h', _channelId],
            ['e', 'joined'],
          ],
          content: '👍',
          sig: 'sig',
        ),
    ];
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: 'message', createdAt: 10), _bounds()],
      ],
    );
    relaySession.noticeResults.add([_joinNotice('joined', 20)]);
    relaySession.auxEvents.addAll(reactions);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    final reactionReads = relaySession.auxFilters
        .where((filter) => filter.kinds.contains(EventKind.reaction))
        .toList();
    expect(reactionReads, hasLength(2));
    expect(reactionReads[1].until, reactions[999].createdAt);
    expect(reactionReads[1].extensions['before_id'], reactions[999].id);
    final joined = formatTimeline(
      container.read(channelMessagesProvider(_channelId)).value!,
      currentPubkey: 'me',
    ).singleWhere((message) => message.id == 'joined');
    expect(joined.reactions.single.count, reactions.length);
    expect(joined.reactions.single.currentUserReactionId, reactions.last.id);
  });

  test('a notice keeps a reaction from below the oldest loaded row', () async {
    const id = _paddedId;
    // The reaction shares the oldest row's second but sorts after it, so it
    // is below the floor while its notice is above it.
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: id('88'), createdAt: 50),
          _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: id('88')),
        ],
      ],
    );
    relaySession.noticeResults.add([_joinNotice(id('22'), 50)]);
    relaySession.auxEvents.add(
      NostrEvent(
        id: id('cc'),
        pubkey: 'bob',
        createdAt: 50,
        kind: EventKind.reaction,
        tags: [
          const ['h', _channelId],
          ['e', id('22')],
        ],
        content: '👍',
        sig: 'sig',
      ),
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    final notice = formatTimeline(
      container.read(channelMessagesProvider(_channelId)).value!,
    ).singleWhere((message) => message.id == id('22'));
    expect(notice.reactions.map((reaction) => reaction.emoji), ['👍']);
  });

  test('notice aux reads name at most 500 targets each', () async {
    final reactions = [
      for (var i = 0; i <= 500; i++)
        NostrEvent(
          id: _paddedId('r${i.toString().padLeft(4, '0')}'),
          pubkey: 'user-$i',
          createdAt: 2000 - i,
          kind: EventKind.reaction,
          tags: const [
            ['h', _channelId],
            ['e', 'joined'],
          ],
          content: '👍',
          sig: 'sig',
        ),
    ];
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: 'message', createdAt: 10), _bounds()],
      ],
    );
    relaySession.noticeResults.add([_joinNotice('joined', 20)]);
    relaySession.auxEvents.addAll([
      ...reactions,
      // Removes the reaction only the second batch names.
      NostrEvent(
        id: 'removal',
        pubkey: 'user-500',
        createdAt: 3000,
        kind: EventKind.deletion,
        tags: [
          const ['h', _channelId],
          ['e', reactions.last.id],
        ],
        content: '',
        sig: 'sig',
      ),
    ]);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    final deletionReads = relaySession.auxFilters.skip(2).toList();
    expect(deletionReads, hasLength(4));
    for (final read in deletionReads) {
      expect(read.tags['#e']!.length, lessThanOrEqualTo(500));
    }
    expect(
      deletionReads.expand((read) => read.tags['#e']!).toSet(),
      reactions.map((event) => event.id).toSet(),
    );
    final joined = formatTimeline(
      container.read(channelMessagesProvider(_channelId)).value!,
    ).singleWhere((message) => message.id == 'joined');
    expect(joined.reactions.single.count, 500);
  });

  for (final rowId in [_paddedId('50'), 'z-row']) {
    test('an empty notice range stops at its message floor: $rowId', () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: rowId, createdAt: 50),
            _bounds(
              hasMore: true,
              cursorCreatedAt: 50,
              cursorId: _paddedId('50'),
            ),
          ],
        ],
      );
      relaySession.noticeResults.addAll([
        <NostrEvent>[],
        // Bound a broken implementation too, so a repeated empty-range read
        // fails the assertion instead of exhausting the test process's heap.
        Exception('unexpected repeated notice range'),
      ]);
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);
      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      expect(relaySession.noticeFilters, hasLength(1));
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .requireValue
            .map((e) => e.id),
        [rowId],
      );
    });
  }

  for (final fails in [false, true]) {
    test(
      'a page that loads during a notice read gets its notices: fails=$fails',
      () async {
        const id = _paddedId;
        final relaySession = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: id('a100'), createdAt: 100),
              _bounds(
                hasMore: true,
                cursorCreatedAt: 100,
                cursorId: id('a100'),
              ),
            ],
            [
              _event(id: id('a10'), createdAt: 10),
              _bounds(dTag: '${_channelId.toLowerCase()}:100:${id('a100')}'),
            ],
          ],
        );
        final firstRead = Completer<List<NostrEvent>>();
        relaySession.noticeResults.addAll([
          firstRead.future,
          [_joinNotice(id('n50'), 50)],
        ]);
        final container = _buildContainer(relaySession);
        addTearDown(container.dispose);

        container.read(channelMessagesProvider(_channelId));
        await relaySession.subscribed;
        await _pumpEventQueue();
        expect(relaySession.noticeFilters, hasLength(1));

        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        expect(await notifier.fetchOlder(), isTrue);
        await _pumpEventQueue();
        expect(relaySession.noticeFilters, hasLength(1));

        if (fails) {
          firstRead.completeError(Exception('notices unavailable'));
        } else {
          firstRead.complete([]);
        }
        await _pumpEventQueue();
        expect(relaySession.noticeFilters, hasLength(2));
        expect(relaySession.noticeFilters.first.since, 100);
        expect(relaySession.noticeFilters.last.since, isNull);
        expect(
          container
              .read(channelMessagesProvider(_channelId))
              .value!
              .map((event) => event.id),
          [id('a10'), id('n50'), id('a100')],
        );
      },
    );
  }

  test('the notice descent stops at its cap', () async {
    const id = _paddedId;
    const pages = 5;
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: id('a10'), createdAt: 10), _bounds()],
      ],
    );
    relaySession.noticeResults.addAll([
      for (var page = 0; page < pages; page++)
        [
          for (var i = 0; i < NostrFilters.channelNoticePageSize; i++)
            _joinNotice(
              id('p$page-${i.toString().padLeft(3, '0')}'),
              10000 - page * NostrFilters.channelNoticePageSize - i,
            ),
        ],
    ]);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    expect(relaySession.noticeFilters, hasLength(4));
    expect(
      container.read(channelMessagesProvider(_channelId)).value,
      hasLength(1 + 4 * NostrFilters.channelNoticePageSize),
    );
  });

  for (final overlaps in [false, true]) {
    test(
      'mixed notice ranges respect the unique cap: overlaps=$overlaps',
      () async {
        const id = _paddedId;
        final shortPages = [
          for (var page = 0; page < 4; page++)
            [
              for (var i = 0; i < 499; i++)
                _joinNotice(
                  id('p$page-${i.toString().padLeft(3, '0')}'),
                  page == 3 ? 2000 : 6000 - page * 1000 - i,
                ),
            ],
        ];
        final tail = [
          for (var i = 0; i < (overlaps ? 498 : 500); i++)
            _joinNotice(id('tail-${i.toString().padLeft(3, '0')}'), 1999 - i),
        ];
        final relaySession = _RecordingRelaySessionNotifier(
          queryResults: [
            for (var page = 0; page < 6; page++)
              [
                _event(id: id('a$page'), createdAt: 5000 - page * 1000),
                _bounds(
                  hasMore: page < 5,
                  cursorCreatedAt: 5000 - page * 1000,
                  cursorId: id('a$page'),
                  dTag: page == 0
                      ? null
                      : '${_channelId.toLowerCase()}:${6000 - page * 1000}:${id('a${page - 1}')}',
                ),
              ],
          ],
        );
        relaySession.noticeResults.addAll([
          ...shortPages,
          [if (overlaps) ...shortPages.last.take(2), ...tail],
        ]);
        final container = _buildContainer(relaySession);
        addTearDown(container.dispose);
        container.read(channelMessagesProvider(_channelId));
        await relaySession.subscribed;
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        for (var page = 1; page < 5; page++) {
          expect(await notifier.fetchOlder(), isTrue);
          await _pumpEventQueue();
        }
        final retained = container
            .read(channelMessagesProvider(_channelId))
            .requireValue
            .where((event) => event.kind == EventKind.systemMessage)
            .toList();
        expect(retained, hasLength(2000));
        expect(retained.map((event) => event.id).toSet(), hasLength(2000));
        expect(
          retained.map((event) => event.id),
          containsAll(tail.take(4).map((e) => e.id)),
        );
        final discarded = tail.skip(4).map((e) => e.id).toSet();
        expect(
          retained.map((event) => event.id),
          isNot(anyElement(isIn(discarded))),
        );
        expect(
          relaySession.auxFilters.expand(
            (filter) => filter.tags['#e'] ?? const <String>[],
          ),
          isNot(anyElement(isIn(discarded))),
          reason:
              'excess notices must not fetch reactions or deletion metadata',
        );
        final reads = relaySession.noticeFilters.length;
        expect(await notifier.fetchOlder(), isTrue);
        await _pumpEventQueue();
        expect(relaySession.noticeFilters, hasLength(reads));
        expect(
          container
              .read(channelMessagesProvider(_channelId))
              .requireValue
              .map((event) => event.id),
          contains(id('a5')),
          reason: 'reaching the notice cap must not stop message paging',
        );
      },
    );
  }

  test('retains historical and live Huddle end events in the window', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _huddleEvent(
            id: 'ended-history',
            kind: EventKind.huddleEnded,
            createdAt: 20,
          ),
          _huddleEvent(
            id: 'started',
            kind: EventKind.huddleStarted,
            createdAt: 10,
          ),
          _bounds(),
        ],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['started', 'ended-history'],
    );

    relaySession.emit(
      _huddleEvent(
        id: 'ended-live',
        kind: EventKind.huddleEnded,
        createdAt: 30,
      ),
    );
    await _pumpEventQueue();

    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['started', 'ended-history', 'ended-live'],
    );
  });

  group('relay deadline owners', () {
    RelayException deadline() =>
        RelayException(503, '{"error":"query timed out"}');
    int threadScans(_RecordingRelaySessionNotifier session) => session
        .queryFilters
        .where((filter) => filter.extensions.containsKey('depth_limit'))
        .length;
    NostrEvent reply(int i) => _event(
      id: indexedThreadId('reply-$i'),
      createdAt: 20 + i,
      extraTags: const [
        ['e', threadIdRoot, '', 'reply'],
      ],
    );

    test('a window deadline does not fall back to websocket history', () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [deadline()],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await session.subscribed;
      await _pumpEventQueue();
      expect(session.operations, ['subscribe', 'query']);
      expect(
        container.read(channelMessagesProvider(_channelId)).hasError,
        true,
      );
    });

    test('a recount deadline ends its retry backoff', () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          deadline(),
          deadline(),
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      for (var i = 0; i < 300; i++) {
        session.emit(reply(i));
      }
      await Future<void>.delayed(const Duration(milliseconds: 2000));
      expect(threadScans(session), 1);
    });
  });

  test('still loads history when live subscription fails', () async {
    final relaySession = _RecordingRelaySessionNotifier(failSubscribe: true);
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;

    relaySession.completeHistory([_event(id: 'history', createdAt: 10)]);
    await _pumpEventQueue();

    final messages = container.read(channelMessagesProvider(_channelId)).value!;
    expect(messages.map((event) => event.id), ['history']);
    expect(relaySession.operations, ['subscribe', 'query', 'fetch']);
  });

  test(
    'keeps live messages when history sync fails after subscribing',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;

      relaySession.emit(_event(id: 'live', createdAt: 20));
      await _pumpEventQueue();

      relaySession.failHistory(Exception('history failed'));
      await _pumpEventQueue();

      final state = container.read(channelMessagesProvider(_channelId));
      expect(state.hasError, isFalse);
      expect(state.value?.map((event) => event.id), ['live']);
      expect(
        container
            .read(channelMessagesProvider(_channelId).notifier)
            .historyRefreshFailed,
        isTrue,
      );
    },
  );

  test(
    'waits for initial history before publishing and preserves deep-link target',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );

      final targetLoad = notifier.loadEventsById(const [
        'a-target',
        'z-target',
      ]);
      relaySession.completeTargetHistory([
        _event(id: 'a-target', createdAt: 10),
        _event(id: 'z-target', createdAt: 10),
      ]);
      await targetLoad;

      expect(
        container.read(channelMessagesProvider(_channelId)).isLoading,
        isTrue,
      );

      relaySession.completeHistory([_event(id: 'm-history', createdAt: 10)]);
      await _pumpEventQueue();

      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['z-target', 'm-history', 'a-target'],
      );
    },
  );

  test('a failed first load keeps its error past a target lookup', () async {
    final relaySession = _RecordingRelaySessionNotifier();
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    final provider = channelMessagesProvider(_channelId);
    container.listen(provider, (_, _) {});
    await relaySession.subscribed;
    final load = container.read(provider.notifier).loadEventsById(const [
      'hit',
    ]);
    await _pumpEventQueue();
    relaySession.failHistory(Exception('history failed'));
    await _pumpEventQueue();
    relaySession.completeTargetHistory([_event(id: 'hit', createdAt: 10)]);
    await load;
    await _pumpEventQueue();

    // A target-only list would replace "Failed to load messages" and Retry.
    expect(container.read(provider).hasError, isTrue);
  });

  List<NostrEvent> olderWindow() => [
    _event(id: _paddedId('a100'), createdAt: 100),
    _event(id: _paddedId('a50'), createdAt: 50),
    _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: _paddedId('a50')),
  ];

  test('a release ends only its own open\'s hold on a target', () async {
    final target = _paddedId('a10');
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [olderWindow()],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    final provider = channelMessagesProvider(_channelId);
    container.listen(provider, (_, _) {});
    await relaySession.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(provider.notifier);
    final first = notifier.loadEventsById([target]);
    await _pumpEventQueue();
    relaySession.completeTargetHistory([_event(id: target, createdAt: 10)]);
    await first;
    expect(notifier.isDetachedTarget(target), isTrue);
    // A second page finds the target already shown, then closes.
    await notifier.loadEventsById([target]);
    notifier.releaseDeepLinkEvents([target]);

    // The first page still holds it above the unloaded history.
    expect(notifier.isDetachedTarget(target), isTrue);
    notifier.releaseDeepLinkEvents([target]);
    expect(notifier.isDetachedTarget(target), isFalse);

    // A target released before its read lands is not pinned.
    final closed = _paddedId('a20');
    final abandoned = notifier.loadEventsById([closed]);
    await _pumpEventQueue();
    notifier.releaseDeepLinkEvents([closed]);
    relaySession.completeTargetHistory([_event(id: closed, createdAt: 20)]);
    await abandoned;
    expect(notifier.isDetachedTarget(closed), isFalse);
  });

  test('pages opening one target share its read, and pages that joined '
      'a failed read share one more', () async {
    final target = _paddedId('a10');
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [olderWindow()],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    final provider = channelMessagesProvider(_channelId);
    container.listen(provider, (_, _) {});
    await relaySession.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(provider.notifier);
    int idReads() => relaySession.historyFilters
        .where((filter) => filter.ids != null)
        .length;

    final first = notifier.loadEventsById([target]);
    final joiners = [
      for (var tap = 0; tap < 3; tap++) notifier.loadEventsById([target]),
    ];
    await _pumpEventQueue();
    expect(idReads(), 1);
    // The first read may have used up its deadline before the others
    // joined it, so they read once more, on a fresh deadline, together.
    relaySession.failTargetHistory(Exception('timed out'));
    await expectLater(first, throwsException);
    await _pumpEventQueue();
    expect(idReads(), 2);
    // A new page joins that read rather than sending a third.
    final later = notifier.loadEventsById([target]);
    await _pumpEventQueue();
    expect(idReads(), 2);
    relaySession.completeTargetHistory([_event(id: target, createdAt: 10)]);
    await Future.wait([...joiners, later]);
    expect(notifier.isDetachedTarget(target), isTrue);
    expect(idReads(), 2);

    // A finished read is not joined: a target it did not return is read
    // afresh on the next open.
    final missing = _paddedId('a20');
    final lost = notifier.loadEventsById([missing]);
    await _pumpEventQueue();
    relaySession.completeTargetHistory(const []);
    await lost;
    final reopen = notifier.loadEventsById([missing]);
    await _pumpEventQueue();
    expect(idReads(), 4);
    relaySession.completeTargetHistory([_event(id: missing, createdAt: 20)]);
    await reopen;
    expect(notifier.isDetachedTarget(missing), isTrue);
  });

  test(
    'a page opened while access was denied releases only its hold',
    () async {
      final target = _paddedId('a10');
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [olderWindow(), olderWindow()],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);
      final provider = channelMessagesProvider(_channelId);
      container.listen(provider, (_, _) {});
      await relaySession.subscribed;
      await _pumpEventQueue();
      final notifier = container.read(provider.notifier);
      Future<void> open() async {
        final load = notifier.loadEventsById([target]);
        await _pumpEventQueue();
        relaySession.completeTargetHistory([_event(id: target, createdAt: 10)]);
        await load;
      }

      await open(); // The first page holds the target through the denial.
      relaySession.closeLive('restricted: not a channel member');
      await _pumpEventQueue();
      expect(notifier.isAccessDenied, isTrue);
      // This open is refused, but its page still releases when it closes.
      await notifier.loadEventsById([target]);
      relaySession.setConnected(false);
      relaySession.setConnected(true);
      await _pumpEventQueue();
      expect(notifier.isAccessDenied, isFalse);
      await open();
      expect(notifier.isDetachedTarget(target), isTrue);
      // The refused page and the third close; the first still holds it.
      notifier.releaseDeepLinkEvents([target]);
      notifier.releaseDeepLinkEvents([target]);
      expect(notifier.isDetachedTarget(target), isTrue);
      notifier.releaseDeepLinkEvents([target]);
      expect(notifier.isDetachedTarget(target), isFalse);
    },
  );

  test('reports a deep-link target above unloaded history', () async {
    const id = _paddedId;
    String cursorKey(int createdAt, String eventId) =>
        '${_channelId.toLowerCase()}:$createdAt:$eventId';
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: id('a100'), createdAt: 100),
          _event(id: id('a50'), createdAt: 50),
          _bounds(hasMore: true, cursorCreatedAt: 50, cursorId: id('a50')),
        ],
        [
          _event(id: id('a30'), createdAt: 30),
          _bounds(dTag: cursorKey(50, id('a50'))),
        ],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);
    final provider = channelMessagesProvider(_channelId);
    container.listen(provider, (_, _) {});
    await relaySession.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(provider.notifier);

    final load = notifier.loadEventsById([id('a10'), id('a100')]);
    await _pumpEventQueue();
    relaySession.completeTargetHistory([
      _event(id: id('a10'), createdAt: 10),
      _event(id: id('a100'), createdAt: 100),
    ]);
    await load;
    expect(notifier.isDetachedTarget(id('a10')), isTrue);
    expect(notifier.isDetachedTarget(id('a100')), isFalse);
    expect(notifier.isDetachedTarget(id('a50')), isFalse);

    // Once history reaches the channel's start, nothing is above a gap.
    expect(await notifier.fetchOlder(), isTrue);
    expect(notifier.isDetachedTarget(id('a10')), isFalse);
  });

  test(
    'keeps a deep-link target whose lookup was held until connect',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);
      container.read(relaySessionProvider);
      relaySession.setConnected(false);
      final provider = channelMessagesProvider(_channelId);
      container.listen(provider, (_, _) {});
      await _pumpEventQueue();

      // The session holds an ID lookup sent while disconnected and answers it
      // after authentication, so the reply crosses the connect's re-init.
      final targetLoad = container.read(provider.notifier).loadEventsById(
        const ['deep-link'],
      );
      relaySession.setConnected(true);
      await relaySession.subscribed;
      relaySession.completeHistory([_event(id: 'newer', createdAt: 20)]);
      await _pumpEventQueue();
      relaySession.completeTargetHistory([
        _event(id: 'deep-link', createdAt: 10),
      ]);
      await targetLoad;
      await _pumpEventQueue();

      expect(container.read(provider).value?.map((event) => event.id), [
        'deep-link',
        'newer',
      ]);
    },
  );

  test(
    'drops a deep-link lookup reply that lands after access denial',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);
      final provider = channelMessagesProvider(_channelId);
      container.listen(provider, (_, _) {});
      await relaySession.subscribed;
      relaySession.completeHistory([_event(id: 'newer', createdAt: 20)]);
      await _pumpEventQueue();

      final targetLoad = container.read(provider.notifier).loadEventsById(
        const ['deep-link'],
      );
      relaySession.closeLive('restricted: not a channel member');
      await _pumpEventQueue();
      relaySession.completeTargetHistory([
        _event(id: 'deep-link', createdAt: 10),
      ]);
      await targetLoad;
      await _pumpEventQueue();

      expect(isRelayAccessDenied(container.read(provider).error!), isTrue);
      expect(container.read(provider).value, isNull);
    },
  );

  test(
    'adds and rolls back a local message in the websocket timeline',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );

      notifier.addLocalMessage(_event(id: 'local', createdAt: 20));
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['local'],
      );

      relaySession.completeHistory([_event(id: 'history', createdAt: 10)]);
      await _pumpEventQueue();

      // The initial history merge must retain a local row even if the relay's
      // history snapshot was taken before that outgoing event was durable.
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['history', 'local'],
      );

      notifier.removeLocalMessage('local');
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['history'],
      );
    },
  );

  test(
    'legacy websocket echo retires ownership without duplicating the row',
    () async {
      final relaySession = _RecordingRelaySessionNotifier();
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final local = _event(id: 'local', createdAt: 20);
      notifier.addLocalMessage(local);

      relaySession.emit(local);
      await _pumpEventQueue();

      expect(container.read(pendingLocalMessagesProvider(_channelId)), isEmpty);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['local'],
      );
    },
  );

  test('adds and rolls back a local message in the channel window', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: 'history', createdAt: 10), _bounds()],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );

    notifier.addLocalMessage(_event(id: 'local', createdAt: 20));
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['history', 'local'],
    );

    notifier.removeLocalMessage('local');
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['history'],
    );
  });

  test(
    'live thread summary survives rolling back an unrelated local row',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: threadIdRoot, createdAt: 10),
            _summary(rootId: threadIdRoot, replyCount: 1),
            _bounds(),
          ],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.addLocalMessage(_event(id: 'local', createdAt: 20));

      relaySession.emit(_summary(rootId: threadIdRoot, replyCount: 2));
      await _pumpEventQueue();
      expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 2);

      notifier.removeLocalMessage('local');

      expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 2);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        [threadIdRoot],
      );
    },
  );

  test('reconnect hydration cannot retain a rolled-back local row', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: 'history', createdAt: 10), _bounds()],
        [_event(id: 'history', createdAt: 10), _bounds()],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    notifier.addLocalMessage(_event(id: 'local', createdAt: 20));

    relaySession.setConnected(false);
    await _pumpEventQueue();
    relaySession.setConnected(true);
    await _pumpEventQueue();
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['history', 'local'],
    );

    notifier.removeLocalMessage('local');
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['history'],
    );
  });

  for (final nested in [false, true]) {
    test(
      'live reply settles a closed thread overlay, nested=$nested',
      () async {
        final relaySession = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              if (nested)
                _event(
                  id: threadIdParent,
                  createdAt: 15,
                  extraTags: const [
                    ['e', threadIdRoot, '', 'reply'],
                  ],
                ),
              _event(id: threadIdRoot, createdAt: 10),
              _bounds(),
            ],
          ],
        );
        final container = _buildContainer(relaySession);
        addTearDown(container.dispose);
        container.read(channelMessagesProvider(_channelId));
        await relaySession.subscribed;
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        final reply = _event(
          id: 'reply',
          createdAt: 20,
          extraTags: [
            if (nested) ['e', threadIdRoot, '', 'root'],
            ['e', nested ? threadIdParent : threadIdRoot, '', 'reply'],
          ],
        );
        notifier.addLocalMessage(reply);
        notifier.completeLocalMessage(reply.id);
        relaySession.emit(reply);
        await _pumpEventQueue();
        expect(container.exists(threadLocalRepliesProvider(args)), isFalse);
        expect(
          container.read(pendingLocalMessagesProvider(_channelId)),
          isEmpty,
        );
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
        );
        expect(entries.single.summary?.replyCount, nested ? 2 : 1);
      },
    );
  }

  test(
    'thread replies are inserted, deduped, and rolled back locally',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'history', createdAt: 10), _bounds()],
          <NostrEvent>[],
          [
            _event(
              id: 'reply',
              createdAt: 20,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
          ],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      final threadSubscription = container.listen(
        threadRepliesWithLocalProvider(args),
        (_, _) {},
      );
      addTearDown(threadSubscription.close);
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final reply = _event(
        id: 'reply',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );

      notifier.addLocalMessage(reply);
      expect(
        container
            .read(threadRepliesWithLocalProvider(args))
            .value
            ?.map((event) => event.id),
        ['reply'],
      );
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['history'],
      );

      relaySession.emit(reply);
      await container.read(threadRepliesProvider(args).future);
      await _pumpEventQueue();
      expect(
        container
            .read(threadRepliesWithLocalProvider(args))
            .value
            ?.map((event) => event.id),
        ['reply'],
      );
      expect(container.read(threadLocalRepliesProvider(args)), isEmpty);
      expect(container.read(pendingLocalMessagesProvider(_channelId)), isEmpty);

      final rejected = _event(
        id: 'rejected',
        createdAt: 21,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      notifier.addLocalMessage(rejected);
      notifier.removeLocalMessage('rejected');
      expect(
        container
            .read(threadRepliesWithLocalProvider(args))
            .value
            ?.map((event) => event.id),
        ['reply'],
      );
    },
  );

  test(
    'thread live echo settles ownership even when the refetch fails',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'history', createdAt: 10), _bounds()],
          <NostrEvent>[],
          Exception('thread refetch failed'),
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      final threadSubscription = container.listen(
        threadRepliesWithLocalProvider(args),
        (_, _) {},
      );
      addTearDown(threadSubscription.close);
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final reply = _event(
        id: 'reply',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      notifier.addLocalMessage(reply);

      relaySession.emit(reply);
      await _pumpEventQueue();

      expect(container.read(pendingLocalMessagesProvider(_channelId)), isEmpty);
      expect(container.read(threadLocalRepliesProvider(args)), isEmpty);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value!
            .map((event) => event.id),
        ['history', 'reply'],
      );
    },
  );

  test(
    'websocket fallback folds live replies into an open thread without refetching',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          Exception('channel window unavailable'),
          <NostrEvent>[],
          Exception('transient thread query error'),
          [
            _event(
              id: 'recovered-reply',
              createdAt: 30,
              extraTags: const [
                ['e', threadIdOtherRoot, '', 'reply'],
              ],
            ),
          ],
        ],
      );
      final container = ProviderContainer(
        retry: (_, _) => null,
        overrides: [relaySessionProvider.overrideWith(() => relaySession)],
      );
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      relaySession.completeHistory([_event(id: 'history', createdAt: 10)]);
      await _pumpEventQueue();
      expect(relaySession.operations, ['subscribe', 'query', 'fetch']);

      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      final subscription = container.listen(
        threadRepliesWithLocalProvider(args),
        (_, _) {},
      );
      addTearDown(subscription.close);
      expect(await container.read(threadRepliesProvider(args).future), isEmpty);
      expect(relaySession.operations, ['subscribe', 'query', 'fetch', 'query']);

      relaySession.emit(
        _event(
          id: 'reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      );
      await _pumpEventQueue();

      expect(
        container
            .read(threadRepliesWithLocalProvider(args))
            .requireValue
            .map((event) => event.id),
        ['reply'],
      );
      expect(relaySession.operations, ['subscribe', 'query', 'fetch', 'query']);

      // A thread whose first query failed with a transient error (no value)
      // still self-heals when a live reply arrives.
      const failedArgs = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdOtherRoot,
      );
      final failedSub = container.listen(
        threadRepliesWithLocalProvider(failedArgs),
        (_, _) {},
      );
      addTearDown(failedSub.close);
      await _pumpEventQueue();
      expect(
        container.read(threadRepliesProvider(failedArgs)).hasError,
        isTrue,
      );
      expect(
        container.read(threadRepliesProvider(failedArgs)).hasValue,
        isFalse,
      );
      final opsBeforeLiveRecovery = relaySession.operations.length;
      relaySession.emit(
        _event(
          id: 'recovered-reply',
          createdAt: 30,
          extraTags: const [
            ['e', threadIdOtherRoot, '', 'reply'],
          ],
        ),
      );
      await _pumpEventQueue();
      expect(relaySession.operations.length, opsBeforeLiveRecovery + 1);
      expect(
        (await container.read(
          threadRepliesProvider(failedArgs).future,
        )).map((event) => event.id),
        ['recovered-reply'],
      );
    },
  );

  test(
    'successful never-echoed send releases ownership but keeps its row across reconnect',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'history', createdAt: 10), _bounds()],
          [_event(id: 'history', createdAt: 10), _bounds()],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.addLocalMessage(_event(id: 'local', createdAt: 20));
      notifier.completeLocalMessage('local');

      expect(container.read(pendingLocalMessagesProvider(_channelId)), isEmpty);
      relaySession.setConnected(false);
      await _pumpEventQueue();
      relaySession.setConnected(true);
      await _pumpEventQueue();

      expect(container.read(pendingLocalMessagesProvider(_channelId)), isEmpty);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['history', 'local'],
      );
    },
  );

  test(
    'window dedupes echoes and orders rapid equal-time local sends',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'history', createdAt: 10), _bounds()],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.addLocalMessage(_event(id: 'z-local', createdAt: 20));
      notifier.addLocalMessage(_event(id: 'a-local', createdAt: 20));
      relaySession.emit(_event(id: 'z-local', createdAt: 20));
      await _pumpEventQueue();

      expect(container.read(pendingLocalMessagesProvider(_channelId)).keys, [
        'a-local',
      ]);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['history', 'z-local', 'a-local'],
      );
    },
  );

  test(
    'a live reply reaches the store so its parent badge can count it',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();

      relaySession.emit(
        _event(
          id: 'reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      );
      await _pumpEventQueue();

      // The reply is retained as the local half of the summary merge. It is
      // filtered out of the main timeline by `buildMainTimelineEntries`, which
      // owns reply visibility.
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        [threadIdRoot, 'reply'],
      );
      expect(
        buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: container
              .read(channelMessagesProvider(_channelId).notifier)
              .threadSummaries,
        ).map((entry) => entry.message.id),
        [threadIdRoot],
      );
    },
  );

  for (final deleted in [false, true]) {
    test(
      'confirmed reply evidence survives stale reconnect (deleted: $deleted)',
      () async {
        final root = _event(id: threadIdRoot, createdAt: 10);
        final reply = _event(
          id: 'reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final relaySession = _RecordingRelaySessionNotifier(
          queryResults: [
            [root, _bounds()],
            [root, _bounds()],
          ],
        );
        final container = _buildContainer(relaySession);
        addTearDown(container.dispose);
        final subscription = container.listen(
          channelMessagesProvider(_channelId),
          (_, _) {},
          fireImmediately: true,
        );
        addTearDown(subscription.close);
        await relaySession.subscribed;
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        // The thread query confirmed the reply, but its live echo and recount
        // were missed. A bounded-staleness reconnect window can still omit it.
        notifier.cacheConfirmedThreadReplies([reply]);
        if (deleted) {
          relaySession.emit(
            NostrEvent(
              id: 'delete-reply',
              pubkey: 'alice',
              createdAt: 30,
              kind: EventKind.deletion,
              tags: const [
                ['h', _channelId],
                ['e', 'reply'],
              ],
              content: '',
              sig: 'sig',
            ),
          );
          await _pumpEventQueue();
        }
        relaySession.setConnected(false);
        await _pumpEventQueue();
        relaySession.setConnected(true);
        await _pumpEventQueue();
        // A subsequent live event rebuilds state from the window store.
        relaySession.emit(_event(id: threadIdUnrelated, createdAt: 40));
        await _pumpEventQueue();
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        final rootEntry = entries.singleWhere(
          (entry) => entry.message.id == threadIdRoot,
        );
        if (deleted) {
          expect(rootEntry.summary, isNull);
        } else {
          expect(rootEntry.summary?.replyCount, 1);
        }
      },
    );
  }

  test(
    'scan preserves a reply acknowledged after query start without an echo',
    () async {
      final scan = Completer<List<NostrEvent>>();
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          scan.future,
          <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.addLocalMessage(
        _event(
          id: 'accepted-late',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      );
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      container.listen(threadRepliesProvider(args), (_, _) {});
      final result = container.read(threadRepliesProvider(args).future);
      await _pumpEventQueue();
      notifier.completeLocalMessage('accepted-late');
      scan.complete([]);
      await result;
      expect(
        notifier.cachedThreadReplyIds(threadIdRoot),
        contains('accepted-late'),
      );
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(entries.single.summary!.replyCount, 1);
    },
  );

  test(
    'thread scan bounds pending deletion proofs and retains excess replies',
    () async {
      NostrEvent marker(int i) => NostrEvent(
        id: 'deletion-$i',
        pubkey: 'author',
        createdAt: 100,
        kind: EventKind.deletion,
        tags: [
          ['h', _channelId],
          ['e', 'pending-$i'],
        ],
        content: '',
        sig: '',
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          <NostrEvent>[],
          [for (var i = 0; i < 20; i++) marker(i)],
          <NostrEvent>[],
          [for (var i = 20; i < 25; i++) marker(i)],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (var i = 0; i < 25; i++) {
        notifier.addLocalMessage(
          _event(
            id: 'pending-$i',
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        );
      }
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      container.listen(threadRepliesProvider(args), (_, _) {});
      await container.read(threadRepliesProvider(args).future);
      int proofs() => session.queryFilters
          .where((f) => f.kinds.contains(EventKind.deletion))
          .length;
      expect(proofs(), 20);
      expect(notifier.unconfirmedThreadReplyIds(threadIdRoot), {
        for (var i = 20; i < 25; i++) 'pending-$i',
      });
      expect(container.read(threadLocalRepliesProvider(args)), hasLength(5));
      container.invalidate(threadRepliesProvider(args));
      await container.read(threadRepliesProvider(args).future);
      expect(proofs(), 25);
      expect(notifier.unconfirmedThreadReplyIds(threadIdRoot), isEmpty);
      expect(container.read(threadLocalRepliesProvider(args)), isEmpty);
    },
  );

  test(
    'deletion proof batches progress past persistent pending replies',
    () async {
      final deletion = NostrEvent(
        id: 'deleted-tail',
        pubkey: 'author',
        createdAt: 100,
        kind: EventKind.deletion,
        tags: const [
          ['e', 'pending-24'],
        ],
        content: '',
        sig: '',
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          <NostrEvent>[],
          <NostrEvent>[],
          <NostrEvent>[],
          [deletion],
          <NostrEvent>[],
          <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (var i = 0; i < 25; i++) {
        notifier.addLocalMessage(
          _event(
            id: 'pending-$i',
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        );
      }
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      final subscription = container.listen(
        threadRepliesProvider(args),
        (_, _) {},
      );
      await container.read(threadRepliesProvider(args).future);
      expect(notifier.unconfirmedThreadReplyIds(threadIdRoot), hasLength(25));
      subscription.close();
      await _pumpEventQueue();
      container.listen(threadRepliesProvider(args), (_, _) {});
      await container.read(threadRepliesProvider(args).future);
      final targets = session.queryFilters
          .where((f) => f.kinds.contains(EventKind.deletion))
          .map((f) => f.tags['#e']!.single)
          .toList();
      expect(targets, hasLength(40));
      expect(targets.take(20), isNot(contains('pending-24')));
      expect(targets.skip(20), contains('pending-24'));
      expect(notifier.unconfirmedThreadReplyIds(threadIdRoot), hasLength(24));
      expect(
        notifier.cachedThreadReplyIds(threadIdRoot),
        isNot(contains('pending-24')),
      );
      container.invalidate(threadRepliesProvider(args));
      await container.read(threadRepliesProvider(args).future);
      final third = session.queryFilters
          .where((f) => f.kinds.contains(EventKind.deletion))
          .skip(40)
          .map((f) => f.tags['#e']!.single)
          .toList();
      expect(third, hasLength(20));
      expect(third.first, 'pending-15');
      expect(third, isNot(contains('pending-24')));
    },
  );

  for (final count in [1, 300]) {
    for (final acknowledgeDuringQuery in [false, true]) {
      test(
        'proof tombstone preserves $count surviving replies (late ACK: $acknowledgeDuringQuery)',
        () async {
          final scan = Completer<List<NostrEvent>>();
          final survivors = [
            for (var i = 0; i < count; i++)
              _event(
                id: 'survivor-$i',
                createdAt: 30 + i,
                extraTags: const [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
          ];
          final session = _RecordingRelaySessionNotifier(
            queryResults: [
              [_event(id: threadIdRoot, createdAt: 10), _bounds()],
              scan.future,
              if (count >= 200) survivors.skip(200).toList(),
              [
                NostrEvent(
                  id: 'offline-deletion',
                  pubkey: 'author',
                  createdAt: 25,
                  kind: EventKind.deletion,
                  tags: const [
                    ['h', _channelId],
                    ['e', 'deleted-local'],
                  ],
                  content: '',
                  sig: '',
                ),
              ],
            ],
          );
          final container = _buildContainer(session);
          addTearDown(container.dispose);
          container.listen(channelMessagesProvider(_channelId), (_, _) {});
          await _pumpEventQueue();
          final notifier = container.read(
            channelMessagesProvider(_channelId).notifier,
          );
          notifier.addLocalMessage(
            _event(
              id: 'deleted-local',
              createdAt: 20,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
          );
          const args = ThreadRepliesArgs(
            channelId: _channelId,
            rootId: threadIdRoot,
          );
          container.listen(threadRepliesProvider(args), (_, _) {});
          final result = container.read(threadRepliesProvider(args).future);
          await _pumpEventQueue();
          if (acknowledgeDuringQuery) {
            notifier.completeLocalMessage('deleted-local');
          }
          scan.complete(survivors.take(200).toList());
          expect(await result, survivors);
          expect(
            notifier.threadSummaries[threadIdRoot]!.descendantCount,
            count,
          );
          expect(notifier.unconfirmedThreadReplyIds(threadIdRoot), isEmpty);
          final entries = buildMainTimelineEntries(
            formatTimeline(
              container.read(channelMessagesProvider(_channelId)).value!,
            ),
            relaySummaries: notifier.threadSummaries,
          );
          expect(entries.single.summary!.replyCount, count);
        },
      );
    }
  }

  for (final kind in [EventKind.deletion, EventKind.nip29DeleteEvent]) {
    test(
      'late live marker does not recount scan-removed reply (kind: $kind)',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            Exception('recount unavailable'),
            Exception('recount unavailable'),
            Exception('recount unavailable'),
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheConfirmedThreadReplies([
          _event(
            id: 'deleted',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        ]);
        final snapshot = notifier.cachedThreadReplyIds(threadIdRoot);
        expect(snapshot, contains('deleted'));
        notifier.cacheCompleteThreadQuery(threadIdRoot, snapshot, [
          for (var i = 0; i < 300; i++)
            _event(
              id: 'survivor-$i',
              createdAt: 30 + i,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ]);
        expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 300);
        session.emit(
          NostrEvent(
            id: 'late-deletion',
            pubkey: 'author',
            createdAt: 25,
            kind: kind,
            tags: const [
              ['h', _channelId],
              ['e', 'deleted'],
            ],
            content: '',
            sig: '',
          ),
        );
        expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 300);
        expect(notifier.threadSummaries[threadIdRoot]!.isLowerBound, isFalse);
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          isEmpty,
        );
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary!.replyCount, 300);
      },
    );
  }

  for (final deletionMarkerAvailable in [false, true]) {
    for (final lateArrival in [false, true]) {
      test(
        'complete thread scan removes absent replies (marker: $deletionMarkerAvailable, late arrival: $lateArrival)',
        () async {
          final query = Completer<List<NostrEvent>>();
          final root = _event(id: threadIdRoot, createdAt: 10);
          final relaySession = _RecordingRelaySessionNotifier(
            queryResults: [
              [root, _bounds()],
              [root, _bounds()],
              query.future,
              <NostrEvent>[
                if (deletionMarkerAvailable)
                  NostrEvent(
                    id: 'offline-deletion',
                    pubkey: 'alice',
                    createdAt: 25,
                    kind: EventKind.deletion,
                    tags: const [
                      ['h', _channelId],
                      ['e', 'deleted-offline'],
                    ],
                    content: '',
                    sig: 'sig',
                  ),
              ],
            ],
          );
          final container = _buildContainer(relaySession);
          addTearDown(container.dispose);
          final channelSubscription = container.listen(
            channelMessagesProvider(_channelId),
            (_, _) {},
            fireImmediately: true,
          );
          addTearDown(channelSubscription.close);
          await _pumpEventQueue();
          final notifier = container.read(
            channelMessagesProvider(_channelId).notifier,
          );
          notifier.cacheConfirmedThreadReplies([
            _event(
              id: 'deleted-offline',
              createdAt: 20,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
          ]);
          relaySession.setConnected(false);
          await _pumpEventQueue();
          relaySession.setConnected(true);
          await _pumpEventQueue();
          const args = ThreadRepliesArgs(
            channelId: _channelId,
            rootId: threadIdRoot,
          );
          final threadSubscription = container.listen(
            threadRepliesProvider(args),
            (_, _) {},
          );
          addTearDown(threadSubscription.close);
          await _pumpEventQueue();
          // Another confirmation arrives after the query starts. Its absence from
          // that query must not erase it along with the old cached reply.
          if (lateArrival) {
            notifier.cacheConfirmedThreadReplies([
              _event(
                id: 'new-arrival',
                createdAt: 30,
                extraTags: const [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
            ]);
          }
          query.complete([]);
          await container.read(threadRepliesProvider(args).future);
          await _pumpEventQueue();
          relaySession.emit(_event(id: threadIdUnrelated, createdAt: 40));
          await _pumpEventQueue();
          final events = container
              .read(channelMessagesProvider(_channelId))
              .value!;
          expect(formatTimeline(events).map((event) => event.id), [
            threadIdRoot,
            if (lateArrival) 'new-arrival',
            threadIdUnrelated,
          ]);
          final merged = mergeThreadEvents(
            container.read(threadRepliesProvider(args)).value!,
            events,
          );
          expect(
            formatTimeline(
              merged,
            ).any((event) => event.id == 'deleted-offline'),
            isFalse,
          );
          final rootEntry = buildMainTimelineEntries(
            formatTimeline(events),
            relaySummaries: notifier.threadSummaries,
          ).singleWhere((entry) => entry.message.id == threadIdRoot);
          final expectedCount = lateArrival ? 1 : 0;
          expect(
            rootEntry.summary?.replyCount,
            expectedCount == 0 ? null : expectedCount,
          );
        },
      );
    }
  }
  test(
    'query-discovered replies enable the root without a local overlay',
    () async {
      final reply = _event(
        id: 'discovered',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          [reply],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      final thread = container.listen(threadRepliesProvider(args), (_, _) {});
      await container.read(threadRepliesProvider(args).future);
      thread.close();
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(entries.single.summary?.replyCount, 1);
      expect(container.exists(threadLocalRepliesProvider(args)), isFalse);
    },
  );

  test('reply counts stay on screen while a reconnect catches up', () async {
    final reconnectPage = Completer<List<NostrEvent>>();
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: threadIdRoot, createdAt: 10),
          _summary(rootId: threadIdRoot, replyCount: 6, createdAt: 10),
          _bounds(),
        ],
        reconnectPage.future,
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 6);

    session.setConnected(false);
    await _pumpEventQueue();
    session.setConnected(true);
    await _pumpEventQueue();
    expect(notifier.isCatchingUp, isTrue);
    expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 6);

    // The replacement window decides, including dropping a summary.
    reconnectPage.complete([
      _event(id: threadIdRoot, createdAt: 10),
      _bounds(),
    ]);
    await _pumpEventQueue();
    expect(notifier.isCatchingUp, isFalse);
    expect(notifier.threadSummaries[threadIdRoot], isNull);
  });

  test('a loaded timeline catches up after reconnecting', () async {
    final reconnectPage = Completer<List<NostrEvent>>();
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: 'first', createdAt: 10), _bounds()],
        reconnectPage.future,
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(notifier.isCatchingUp, isFalse);

    session.setConnected(false);
    await _pumpEventQueue();
    expect(notifier.isCatchingUp, isFalse);
    session.setConnected(true);
    await _pumpEventQueue();
    expect(notifier.isCatchingUp, isTrue);

    bool? catchingUpWhenPublished;
    container.listen(channelMessagesProvider(_channelId), (_, _) {
      catchingUpWhenPublished = notifier.isCatchingUp;
    });
    reconnectPage.complete([
      _event(id: 'missed', createdAt: 20),
      _event(id: 'first', createdAt: 10),
      _bounds(),
    ]);
    await _pumpEventQueue();
    expect(notifier.isCatchingUp, isFalse);
    expect(catchingUpWhenPublished, isFalse);
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value!
          .map((event) => event.id),
      contains('missed'),
    );
  });

  test(
    'a failed catch-up after reconnecting tells listeners it ended',
    () async {
      final reconnectPage = Completer<List<NostrEvent>>();
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'first', createdAt: 10), _bounds()],
          reconnectPage.future,
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      session.setConnected(false);
      await _pumpEventQueue();
      session.setConnected(true);
      await _pumpEventQueue();
      expect(notifier.isCatchingUp, isTrue);

      final catchingUpWhenNotified = <bool>[];
      container.listen(channelMessagesProvider(_channelId), (_, _) {
        catchingUpWhenNotified.add(notifier.isCatchingUp);
      });
      reconnectPage.completeError(
        RelayException(503, '{"error":"query timed out"}'),
      );
      await _pumpEventQueue();
      expect(notifier.isCatchingUp, isFalse);
      expect(catchingUpWhenNotified, [false]);
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value!
            .map((event) => event.id),
        ['first'],
      );
    },
  );

  test('reconnect evicts reply evidence outside the newest window', () async {
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdOldDashRoot, createdAt: 10), _bounds()],
        [_event(id: threadIdNewDashRoot, createdAt: 30), _bounds()],
        [_event(id: threadIdNewDashRoot, createdAt: 30), _bounds()],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    notifier.cacheConfirmedThreadReplies([
      _event(
        id: 'old-reply',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdOldDashRoot, '', 'reply'],
        ],
      ),
    ]);
    for (var cycle = 0; cycle < 2; cycle++) {
      session.setConnected(false);
      await _pumpEventQueue();
      session.setConnected(true);
      await _pumpEventQueue();
      expect(notifier.cachedThreadReplyIds(threadIdOldDashRoot), isEmpty);
      session.emit(
        _event(id: 'window-publication-$cycle', createdAt: 50 + cycle),
      );
      await _pumpEventQueue();
      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value!
            .any((event) => event.id == 'old-reply'),
        isFalse,
      );
      notifier.cacheConfirmedThreadReplies([
        _event(
          id: 'new-reply',
          createdAt: 40,
          extraTags: const [
            ['e', threadIdNewDashRoot, '', 'reply'],
          ],
        ),
      ]);
    }
    expect(notifier.cachedThreadReplyIds(threadIdNewDashRoot), {'new-reply'});
  });

  for (final nested in [false, true]) {
    for (final fetched in [false, true]) {
      test(
        'deletion settles retained local overlay (nested: $nested, fetched: $fetched)',
        () async {
          final deletion = NostrEvent(
            id: 'delete',
            pubkey: 'alice',
            createdAt: 30,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', 'local'],
            ],
            content: '',
            sig: 'sig',
          );
          final session = _RecordingRelaySessionNotifier(
            queryResults: [
              [_event(id: threadIdRoot, createdAt: 10), _bounds()],
              <NostrEvent>[],
              [deletion],
            ],
          );
          final container = _buildContainer(session);
          addTearDown(container.dispose);
          container.listen(channelMessagesProvider(_channelId), (_, _) {});
          await _pumpEventQueue();
          final notifier = container.read(
            channelMessagesProvider(_channelId).notifier,
          );
          notifier.addLocalMessage(
            _event(
              id: 'local',
              createdAt: 20,
              extraTags: [
                if (nested) ['e', threadIdRoot, '', 'root'],
                ['e', nested ? threadIdParent : threadIdRoot, '', 'reply'],
              ],
            ),
          );
          notifier.completeLocalMessage('local');
          const args = ThreadRepliesArgs(
            channelId: _channelId,
            rootId: threadIdRoot,
          );
          if (fetched) {
            container.listen(threadRepliesProvider(args), (_, _) {});
            await container.read(threadRepliesProvider(args).future);
          } else {
            session.emit(deletion);
          }
          await _pumpEventQueue();
          expect(container.exists(threadLocalRepliesProvider(args)), isFalse);
          expect(notifier.cachedThreadReplyIds(threadIdRoot), isEmpty);
          final entries = buildMainTimelineEntries(
            formatTimeline(
              container.read(channelMessagesProvider(_channelId)).value!,
            ),
            relaySummaries: notifier.threadSummaries,
          );
          expect(entries.single.summary, isNull);
        },
      );
    }
  }

  test(
    'complete scan clears all missing retained replies beyond the old deletion cap',
    () async {
      final replies = [
        for (var i = 0; i < 600; i++)
          _event(
            id: indexedThreadId('reply-$i'),
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          replies.take(200).toList(),
          replies.skip(200).take(200).toList(),
          replies.skip(400).toList(),
          <NostrEvent>[],
          <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      container.listen(threadRepliesProvider(args), (_, _) {});
      expect(
        await container.read(threadRepliesProvider(args).future),
        hasLength(600),
      );
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      expect(notifier.cachedThreadReplyIds(threadIdRoot), hasLength(256));
      expect(
        container.read(channelMessagesProvider(_channelId)).value,
        hasLength(257),
      );
      container.invalidate(threadRepliesProvider(args));
      await container.read(threadRepliesProvider(args).future);
      final deletionFilters = session.queryFilters
          .where((filter) => filter.kinds.contains(EventKind.deletion))
          .toList();
      expect(deletionFilters, isEmpty);
      expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 0);
      expect(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ).map((event) => event.id),
        [threadIdRoot],
      );
    },
  );

  test(
    'reply payload cache has a channel-wide bound across many roots',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.cacheConfirmedThreadReplies([
        for (var root = 0; root < 12; root++)
          for (var i = 0; i < 300; i++)
            _event(
              id: '$root-$i',
              createdAt: 20 + root * 300 + i,
              extraTags: [
                ['e', indexedThreadId('root-$root'), '', 'reply'],
              ],
            ),
      ]);
      final events = container.read(channelMessagesProvider(_channelId)).value!;
      expect(
        events.where((event) => event.threadReference.parentId != null),
        hasLength(2048),
      );
      for (var root = 0; root < 12; root++) {
        expect(
          notifier.cachedThreadReplyIds(indexedThreadId('root-$root')).length,
          lessThanOrEqualTo(256),
        );
      }
    },
  );

  test(
    'pinned off-window root retains query-discovered reply evidence',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: 'newest', createdAt: 100), _bounds()],
          [
            _event(
              id: 'old-reply',
              createdAt: 20,
              extraTags: const [
                ['e', threadIdOldDashRoot, '', 'reply'],
              ],
            ),
          ],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final load = notifier.loadEventsById([threadIdOldDashRoot]);
      session.completeTargetHistory([
        _event(id: threadIdOldDashRoot, createdAt: 10),
      ]);
      await load;
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdOldDashRoot,
      );
      final thread = container.listen(threadRepliesProvider(args), (_, _) {});
      await container.read(threadRepliesProvider(args).future);
      thread.close();
      await _pumpEventQueue();
      session.emit(_event(id: 'live', createdAt: 110));
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(
        entries
            .singleWhere((entry) => entry.message.id == threadIdOldDashRoot)
            .summary
            ?.replyCount,
        1,
      );
    },
  );

  for (final source in ['ack', 'live']) {
    test(
      '$source replies obey payload bounds without reopening threads',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        for (var root = 0; root < 9; root++) {
          for (var i = 0; i < 300; i++) {
            final reply = _event(
              id: '$root-$i',
              createdAt: 20 + root * 300 + i,
              extraTags: [
                ['e', indexedThreadId('root-$root'), '', 'reply'],
              ],
            );
            if (source == 'ack') {
              notifier.addLocalMessage(reply);
              notifier.completeLocalMessage(reply.id);
            } else {
              session.emit(reply);
            }
          }
          expect(
            notifier.cachedThreadReplyIds(indexedThreadId('root-$root')).length,
            lessThanOrEqualTo(256),
          );
        }
        await _pumpEventQueue();
        expect(
          container
              .read(channelMessagesProvider(_channelId))
              .value!
              .where((event) => event.threadReference.parentId != null),
          hasLength(2048),
        );
        expect(
          container.read(pendingLocalMessagesProvider(_channelId)),
          isEmpty,
        );
        for (var root = 0; root < 9; root++) {
          expect(
            container.exists(
              threadLocalRepliesProvider(
                ThreadRepliesArgs(
                  channelId: _channelId,
                  rootId: indexedThreadId('root-$root'),
                ),
              ),
            ),
            isFalse,
          );
        }
      },
    );
  }

  for (final count in [257, 600]) {
    test(
      'complete scan preserves $count reply summary through reconnect and reopen',
      () async {
        final replies = [
          for (var i = 0; i < count; i++)
            _event(
              id: indexedThreadId('reply-$i'),
              createdAt: 20 + i,
              extraTags: [
                if (count == 600 && i > 0) ['e', threadIdRoot, '', 'root'],
                [
                  'e',
                  count == 600 && i > 0 ? threadIdReplyZero : threadIdRoot,
                  '',
                  'reply',
                ],
              ],
            ),
        ];
        final pages = <List<NostrEvent>>[];
        for (var start = 0; start < count; start += 200) {
          pages.add(replies.skip(start).take(200).toList());
        }
        if (count % 200 == 0) pages.add([]);
        final window = [_event(id: threadIdRoot, createdAt: 10), _bounds()];
        final session = _RecordingRelaySessionNotifier(
          queryResults: [window, ...pages, window, ...pages, ...pages],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        final thread = container.listen(threadRepliesProvider(args), (_, _) {});
        expect(
          await container.read(threadRepliesProvider(args).future),
          hasLength(count),
        );
        thread.close();
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        void checkSummary() {
          final entries = buildMainTimelineEntries(
            formatTimeline(
              container.read(channelMessagesProvider(_channelId)).value!,
            ),
            relaySummaries: notifier.threadSummaries,
          );
          expect(
            entries
                .singleWhere((entry) => entry.message.id == threadIdRoot)
                .summary
                ?.replyCount,
            count,
          );
          expect(notifier.cachedThreadReplyIds(threadIdRoot), hasLength(256));
          expect(
            notifier.threadSummaries[threadIdRoot]?.lastReplyAt,
            19 + count,
          );
          expect(notifier.threadSummaries[threadIdRoot]?.participantPubkeys, [
            'alice',
          ]);
        }

        checkSummary();
        if (count == 600) {
          expect(
            notifier
                .cachedThreadReplyIds(threadIdRoot)
                .contains(threadIdReplyZero),
            isFalse,
          );
        }
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await _pumpEventQueue();
        await Future<void>.delayed(const Duration(milliseconds: 300));
        session.emit(_event(id: threadIdUnrelated, createdAt: 1000));
        checkSummary();
        final reopened = container.listen(
          threadRepliesProvider(args),
          (_, _) {},
        );
        expect(
          await container.read(threadRepliesProvider(args).future),
          hasLength(count),
        );
        checkSummary();
        reopened.close();
        final scans = session.queryFilters
            .where((filter) => filter.extensions.containsKey('depth_limit'))
            .toList();
        expect(scans.first.extensions['thread_cursor'], -1);
        expect(scans.first.extensions['thread_cursor_id'], '0' * 64);
      },
    );
  }

  test('unscoped proof reconciles other retained channel targets', () async {
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: threadIdRoot, createdAt: 10),
          _event(id: threadIdOtherRoot, createdAt: 9),
          _event(id: threadIdUnrelated, createdAt: 8),
          _summary(rootId: threadIdUnrelated, replyCount: 2),
          _bounds(),
        ],
        <NostrEvent>[],
        <NostrEvent>[],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    for (final root in [threadIdRoot, threadIdOtherRoot]) {
      notifier.cacheCompleteThreadQuery(root, {}, [
        _event(
          id: '$root-reply',
          createdAt: 20,
          extraTags: [
            ['e', root, '', 'reply'],
          ],
        ),
      ]);
    }
    final deletion = NostrEvent(
      id: 'multi-target-proof',
      pubkey: 'author',
      createdAt: 30,
      kind: EventKind.deletion,
      tags: const [
        ['e', '$threadIdRoot-reply'],
        ['e', '$threadIdOtherRoot-reply'],
        ['e', 'outside-channel'],
      ],
      content: '',
      sig: 'original-signature',
    );
    notifier.cacheThreadDeletions(
      [deletion],
      scopedTargetIds: {'$threadIdRoot-reply'},
    );
    expect(notifier.cachedThreadReplyIds(threadIdOtherRoot), isEmpty);
    expect(notifier.threadSummaries[threadIdOtherRoot]?.descendantCount, 0);
    expect(
      notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
      isFalse,
    );
    await Future<void>.delayed(const Duration(milliseconds: 350));
    expect(notifier.threadSummaries[threadIdOtherRoot]?.descendantCount, 0);
    expect(notifier.threadSummaries[threadIdOtherRoot]?.isLowerBound, isFalse);
    expect(
      session.queryFilters.where(
        (filter) => filter.extensions['resolve_thread_roots'] == true,
      ),
      isEmpty,
    );
    final cached = container
        .read(channelMessagesProvider(_channelId))
        .value!
        .singleWhere((event) => event.id == deletion.id);
    expect(cached, same(deletion));
  });

  for (final multiTarget in [false, true]) {
    test(
      'unacknowledged reply needs deletion proof (multi-target: $multiTarget)',
      () async {
        final deletion = NostrEvent(
          id: 'delete-pending',
          pubkey: 'alice',
          createdAt: 30,
          kind: EventKind.deletion,
          tags: [
            ['e', 'pending'],
            if (multiTarget) ['e', 'another-target'],
          ],
          content: '',
          sig: 'sig',
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: threadIdRoot, createdAt: 10),
              _event(id: threadIdUnrelated, createdAt: 9),
              _summary(rootId: threadIdUnrelated, replyCount: 2),
              _bounds(),
            ],
            <NostrEvent>[],
            <NostrEvent>[],
            <NostrEvent>[],
            [deletion],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.addLocalMessage(
          _event(
            id: 'pending',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        );
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        container.listen(threadRepliesProvider(args), (_, _) {});
        await container.read(threadRepliesProvider(args).future);
        expect(
          container.read(threadLocalRepliesProvider(args)).single.id,
          'pending',
        );
        container.invalidate(threadRepliesProvider(args));
        await container.read(threadRepliesProvider(args).future);
        await _pumpEventQueue();
        expect(container.exists(threadLocalRepliesProvider(args)), isFalse);
        expect(
          container.read(pendingLocalMessagesProvider(_channelId)),
          isEmpty,
        );
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          isFalse,
        );
        expect(
          session.queryFilters.where(
            (filter) => filter.extensions['resolve_thread_roots'] == true,
          ),
          isEmpty,
        );
        final filters = session.queryFilters.where(
          (filter) => filter.kinds.contains(EventKind.deletion),
        );
        expect(filters, hasLength(2));
        expect(
          filters.every(
            (filter) =>
                filter.limit == 1 && filter.tags['#e']!.single == 'pending',
          ),
          isTrue,
        );
      },
    );
  }

  test(
    '600 live replies coalesce into one exact recount before reopen',
    () async {
      final replies = [
        for (var i = 0; i < 600; i++)
          _event(
            id: 'live-$i',
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final pages = [
        replies.take(200).toList(),
        replies.skip(200).take(200).toList(),
        replies.skip(400).toList(),
        <NostrEvent>[],
      ];
      final window = [_event(id: threadIdRoot, createdAt: 10), _bounds()];
      final session = _RecordingRelaySessionNotifier(
        queryResults: [window, ...pages, window, ...pages, ...pages],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (final reply in replies) {
        session.emit(reply);
      }
      await Future<void>.microtask(() {});
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isTrue);
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        isEmpty,
      );
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 600);
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
      expect(notifier.cachedThreadReplyIds(threadIdRoot), hasLength(256));
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(4),
      );
      const args = ThreadRepliesArgs(
        channelId: _channelId,
        rootId: threadIdRoot,
      );
      expect(container.exists(threadRepliesProvider(args)), isFalse);
      session.setConnected(false);
      await _pumpEventQueue();
      session.setConnected(true);
      await _pumpEventQueue();
      await Future<void>.delayed(const Duration(milliseconds: 300));
      session.emit(_event(id: threadIdUnrelated, createdAt: 1000));
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(
        entries
            .singleWhere((entry) => entry.message.id == threadIdRoot)
            .summary
            ?.replyCount,
        600,
      );
      final reopened = container.listen(threadRepliesProvider(args), (_, _) {});
      expect(
        await container.read(threadRepliesProvider(args).future),
        hasLength(600),
      );
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
      reopened.close();
    },
  );

  test(
    'overflow refreshes run at most two scans and stop on disposal',
    () async {
      final gates = [for (var i = 0; i < 3; i++) Completer<List<NostrEvent>>()];
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            for (var root = 2; root >= 0; root--)
              _event(id: indexedThreadId('root-$root'), createdAt: 10 + root),
            _bounds(),
          ],
          ...gates.map((gate) => gate.future),
        ],
      );
      final container = _buildContainer(session);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      for (var root = 0; root < 3; root++) {
        for (var i = 0; i < 300; i++) {
          session.emit(
            _event(
              id: '$root-$i',
              createdAt: 20 + i,
              extraTags: [
                ['e', indexedThreadId('root-$root'), '', 'reply'],
              ],
            ),
          );
        }
      }
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(2),
      );
      gates[0].complete([]);
      gates[1].complete([]);
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(3),
      );
      container.dispose();
      gates[2].complete([]);
      await _pumpEventQueue();
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(3),
      );
    },
  );

  test(
    'reconnect supersedes an in-flight overflow recount and resumes it',
    () async {
      final oldScan = Completer<List<NostrEvent>>();
      final replies = [
        for (var i = 0; i < 300; i++)
          _event(
            id: indexedThreadId('reply-$i'),
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final window = [_event(id: threadIdRoot, createdAt: 10), _bounds()];
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          window,
          oldScan.future,
          window,
          replies.take(200).toList(),
          replies.skip(200).toList(),
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (final reply in replies) {
        session.emit(reply);
      }
      await Future<void>.delayed(const Duration(milliseconds: 300));
      session.setConnected(false);
      await _pumpEventQueue();
      session.setConnected(true);
      await _pumpEventQueue();
      oldScan.complete(replies.take(200).toList());
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 300);
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(3),
      );
    },
  );

  test('exhausted overflow recount resumes on new activity', () async {
    final replies = [
      for (var i = 0; i < 301; i++)
        _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
    ];
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        for (var i = 0; i < 3; i++) Exception('recount unavailable'),
        replies.take(200).toList(),
        replies.skip(200).toList(),
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    for (final reply in replies.take(300)) {
      session.emit(reply);
    }
    await Future<void>.delayed(const Duration(milliseconds: 2000));
    expect(
      session.queryFilters.where(
        (filter) => filter.extensions.containsKey('depth_limit'),
      ),
      hasLength(3),
    );
    expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isTrue);
    session.emit(replies.last);
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 301);
    expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
  });

  test('a fresh relay summary cancels the queued overflow scan', () async {
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdRoot, createdAt: 10), _bounds()],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    for (var i = 0; i < 300; i++) {
      session.emit(
        _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      );
    }
    session.emit(
      _summary(rootId: threadIdRoot, replyCount: 300, createdAt: 400),
    );
    await Future<void>.delayed(const Duration(milliseconds: 300));
    final summary = container
        .read(channelMessagesProvider(_channelId).notifier)
        .threadSummaries[threadIdRoot];
    expect(summary?.descendantCount, 300);
    expect(summary?.isLowerBound, isFalse);
    expect(
      session.queryFilters.where(
        (filter) => filter.extensions.containsKey('depth_limit'),
      ),
      isEmpty,
    );
  });

  test('overflow recounts pause while the channel has no listeners', () async {
    final replies = [
      for (var i = 0; i < 300; i++)
        _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
    ];
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        replies.take(200).toList(),
        replies.skip(200).toList(),
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    final subscription = container.listen(
      channelMessagesProvider(_channelId),
      (_, _) {},
    );
    await _pumpEventQueue();
    for (final reply in replies) {
      session.emit(reply);
    }
    subscription.close();
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(
      session.queryFilters.where(
        (filter) => filter.extensions.containsKey('depth_limit'),
      ),
      isEmpty,
    );
    final resumed = container.listen(
      channelMessagesProvider(_channelId),
      (_, _) {},
    );
    await Future<void>.delayed(const Duration(milliseconds: 300));
    final summary = container
        .read(channelMessagesProvider(_channelId).notifier)
        .threadSummaries[threadIdRoot];
    expect(summary?.descendantCount, 300);
    expect(summary?.isLowerBound, isFalse);
    resumed.close();
  });

  test('a newer route query wins over an older background recount', () async {
    final oldScan = Completer<List<NostrEvent>>();
    final replies = [
      for (var i = 0; i < 400; i++)
        _event(
          id: indexedThreadId('reply-$i'),
          createdAt: 20 + i,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
    ];
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        oldScan.future,
        replies.take(200).toList(),
        replies.skip(200).toList(),
        <NostrEvent>[],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    for (final reply in replies.take(300)) {
      session.emit(reply);
    }
    await Future<void>.delayed(const Duration(milliseconds: 300));
    const args = ThreadRepliesArgs(channelId: _channelId, rootId: threadIdRoot);
    container.listen(threadRepliesProvider(args), (_, _) {});
    expect(
      await container.read(threadRepliesProvider(args).future),
      hasLength(400),
    );
    oldScan.complete([]);
    await _pumpEventQueue();
    final summary = container
        .read(channelMessagesProvider(_channelId).notifier)
        .threadSummaries[threadIdRoot];
    expect(summary?.descendantCount, 400);
    expect(summary?.isLowerBound, isFalse);
  });

  for (final fetched in [false, true]) {
    for (final count in [1, 257, 600]) {
      test(
        '$fetched deletion recounts a queried $count-reply aggregate',
        () async {
          final replies = [
            for (var i = 0; i < count; i++)
              _event(
                id: indexedThreadId('reply-$i'),
                createdAt: 20 + i,
                extraTags: const [
                  ['e', threadIdRoot, '', 'reply'],
                ],
              ),
          ];
          final remaining = replies.skip(1).toList();
          final session = _RecordingRelaySessionNotifier(
            queryResults: [
              [_event(id: threadIdRoot, createdAt: 10), _bounds()],
              for (var i = 0; i < remaining.length; i += 200)
                remaining.skip(i).take(200).toList(),
              if (remaining.length % 200 == 0) <NostrEvent>[],
            ],
          );
          final container = _buildContainer(session);
          addTearDown(container.dispose);
          container.listen(channelMessagesProvider(_channelId), (_, _) {});
          await _pumpEventQueue();
          final notifier = container.read(
            channelMessagesProvider(_channelId).notifier,
          );
          notifier.cacheCompleteThreadQuery(threadIdRoot, {}, replies);
          expect(
            notifier.threadSummaries[threadIdRoot]?.descendantCount,
            count,
          );
          if (count == 600) {
            expect(
              notifier.cachedThreadReplyIds(threadIdRoot),
              isNot(contains(threadIdReplyZero)),
            );
          }
          final deletion = NostrEvent(
            id: 'delete-first',
            pubkey: 'author',
            createdAt: 1000,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', threadIdReplyZero],
            ],
            content: '',
            sig: '',
          );
          if (fetched) {
            notifier.cacheThreadDeletions([deletion]);
          } else {
            session.emit(deletion);
            await Future<void>.microtask(() {});
          }
          expect(
            notifier.threadSummaries[threadIdRoot]?.descendantCount,
            count - 1,
          );
          expect(
            notifier.threadSummaries[threadIdRoot]?.isCountPending,
            isFalse,
          );
          expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isTrue);
          await Future<void>.delayed(const Duration(milliseconds: 300));
          expect(
            notifier.threadSummaries[threadIdRoot]?.descendantCount,
            count - 1,
          );
          expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
          final entries = buildMainTimelineEntries(
            formatTimeline(
              container.read(channelMessagesProvider(_channelId)).value!,
            ),
            relaySummaries: notifier.threadSummaries,
          );
          expect(
            entries
                .singleWhere((entry) => entry.message.id == threadIdRoot)
                .summary
                ?.replyCount,
            count == 1 ? null : count - 1,
          );
        },
      );
    }
  }

  for (final refreshedCount in [-1, 0, 300, 700]) {
    test(
      'reconnect summary replaces queried count with $refreshedCount',
      () async {
        final root = _event(id: threadIdRoot, createdAt: 10);
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [root, _bounds()],
            [
              root,
              if (refreshedCount >= 0)
                _summary(
                  rootId: threadIdRoot,
                  replyCount: refreshedCount,
                  createdAt: 1000,
                ),
              _bounds(),
            ],
            if (refreshedCount <= 0) <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [
          for (var i = 0; i < 600; i++)
            _event(
              id: indexedThreadId('reply-$i'),
              createdAt: 20 + i,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ]);
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await _pumpEventQueue();
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(
          notifier.threadSummaries[threadIdRoot]?.descendantCount,
          refreshedCount < 0 ? 0 : refreshedCount,
        );
        expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((entry) => entry.message.id == threadIdRoot)
              .summary
              ?.replyCount,
          refreshedCount <= 0 ? null : refreshedCount,
        );
      },
    );
  }

  test(
    'unknown deletion preserves unrelated navigation after recount failure',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: threadIdUnrelated, createdAt: 10),
            _summary(rootId: threadIdUnrelated, replyCount: 1),
            _bounds(),
          ],
          Exception('recount unavailable'),
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      session.emit(
        NostrEvent(
          id: 'deletion',
          pubkey: 'author',
          createdAt: 1000,
          kind: EventKind.deletion,
          tags: const [
            ['h', _channelId],
            ['e', 'unknown-old-reply'],
          ],
          content: '',
          sig: '',
        ),
      );
      await Future<void>.delayed(const Duration(milliseconds: 300));
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final summary = notifier.threadSummaries[threadIdUnrelated];
      expect(summary?.descendantCount, 1);
      expect(summary?.isCountPending, isTrue);
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(entries.single.summary?.replyCount, 1);
      expect(entries.single.summary?.isCountPending, isTrue);
    },
  );

  for (final olderCount in [0, 3]) {
    test(
      'pagination reconciles pinned-root query totals to $olderCount',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: 'newest', createdAt: 100),
              _bounds(hasMore: true, cursorCreatedAt: 100, cursorId: 'newest'),
            ],
            [
              _event(id: threadIdOldDashRoot, createdAt: 10),
              if (olderCount > 0)
                _summary(rootId: threadIdOldDashRoot, replyCount: olderCount),
              _bounds(dTag: '${_channelId.toLowerCase()}:100:newest'),
            ],
            if (olderCount == 0) <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        final load = notifier.loadEventsById([threadIdOldDashRoot]);
        session.completeTargetHistory([
          _event(id: threadIdOldDashRoot, createdAt: 10),
        ]);
        await load;
        notifier.cacheCompleteThreadQuery(threadIdOldDashRoot, {}, [
          _event(
            id: 'old-reply',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdOldDashRoot, '', 'reply'],
            ],
          ),
        ]);
        expect(
          notifier.threadSummaries[threadIdOldDashRoot]?.descendantCount,
          1,
        );
        expect(await notifier.fetchOlder(), isTrue);
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(
          notifier.threadSummaries[threadIdOldDashRoot]?.descendantCount,
          olderCount,
        );
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((entry) => entry.message.id == threadIdOldDashRoot)
              .summary
              ?.replyCount,
          olderCount == 0 ? null : olderCount,
        );
      },
    );
  }

  test(
    'continued replies do not restart an active paginated recount',
    () async {
      final replies = [
        for (var i = 0; i < 603; i++)
          _event(
            id: indexedThreadId('reply-$i'),
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
      ];
      final gates = [for (var i = 0; i < 4; i++) Completer<List<NostrEvent>>()];
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          for (final gate in gates) gate.future,
          for (var i = 0; i < 603; i += 200) replies.skip(i).take(200).toList(),
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      for (final reply in replies.take(300)) {
        session.emit(reply);
      }
      await Future<void>.delayed(const Duration(milliseconds: 300));
      for (var page = 0; page < 3; page++) {
        session.emit(replies[600 + page]);
        gates[page].complete(replies.skip(page * 200).take(200).toList());
        await _pumpEventQueue();
        final scans = session.queryFilters
            .where((filter) => filter.extensions.containsKey('depth_limit'))
            .toList();
        expect(scans, hasLength(page + 2));
        expect(
          scans.last.extensions['thread_cursor'],
          replies[(page + 1) * 200 - 1].createdAt,
        );
      }
      gates.last.complete([]);
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 603);
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 603);
      expect(notifier.threadSummaries[threadIdRoot]?.isLowerBound, isFalse);
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        hasLength(8),
      );
    },
  );

  for (final newest in [false, true]) {
    test(
      'page launched before route query cannot supersede it (newest: $newest)',
      () async {
        final page = Completer<List<NostrEvent>>();
        final scan = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: 'newest', createdAt: 100),
              _bounds(hasMore: true, cursorCreatedAt: 100, cursorId: 'newest'),
            ],
            page.future,
            scan.future,
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        final load = notifier.loadEventsById([threadIdOldDashRoot]);
        session.completeTargetHistory([
          _event(id: threadIdOldDashRoot, createdAt: 10),
        ]);
        await load;
        Future<bool>? older;
        if (newest) {
          session.setConnected(false);
          await _pumpEventQueue();
          session.setConnected(true);
          await _pumpEventQueue();
        } else {
          older = notifier.fetchOlder();
        }
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdOldDashRoot,
        );
        container.listen(threadRepliesProvider(args), (_, _) {});
        final thread = container.read(threadRepliesProvider(args).future);
        await _pumpEventQueue();
        page.complete([
          _event(id: threadIdOldDashRoot, createdAt: 10),
          _bounds(
            dTag: newest
                ? '${_channelId.toLowerCase()}:head'
                : '${_channelId.toLowerCase()}:100:newest',
          ),
        ]);
        if (older != null) await older;
        await _pumpEventQueue();
        scan.complete([
          _event(
            id: 'reply',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdOldDashRoot, '', 'reply'],
            ],
          ),
        ]);
        await thread;
        expect(
          session.historyFilters.where((filter) => filter.ids == null),
          isEmpty,
        );
        expect(
          notifier.threadSummaries[threadIdOldDashRoot]?.descendantCount,
          1,
        );
      },
    );
  }

  test(
    'unknown deletion performs one ownership lookup without recount fan-out',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            for (var i = 39; i >= 0; i--) ...[
              _event(id: indexedThreadId('root-$i'), createdAt: 10 + i),
              _summary(rootId: indexedThreadId('root-$i'), replyCount: 1),
            ],
            _bounds(),
          ],
          <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      for (final kind in [EventKind.deletion, EventKind.nip29DeleteEvent]) {
        session.emit(
          NostrEvent(
            id: 'delete-$kind',
            pubkey: 'author',
            createdAt: 100,
            kind: kind,
            tags: const [
              ['h', _channelId],
              ['e', 'unknown'],
            ],
            content: '',
            sig: '',
          ),
        );
      }
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(
        session.queryFilters.where(
          (filter) => filter.ids?.contains('unknown') ?? false,
        ),
        hasLength(1),
      );
      expect(
        session.queryFilters.where(
          (filter) => filter.extensions.containsKey('depth_limit'),
        ),
        isEmpty,
      );
      final summaries = container
          .read(channelMessagesProvider(_channelId).notifier)
          .threadSummaries;
      expect(summaries, hasLength(40));
      expect(
        summaries.values.every(
          (summary) => summary.descendantCount == 1 && summary.isCountPending,
        ),
        isTrue,
      );
    },
  );

  test(
    'known deletion fences an older ownership response before recount',
    () async {
      final ownership = Completer<List<NostrEvent>>();
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          ownership.future,
          <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [
        _event(
          id: 'known',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        ),
      ]);
      for (final target in ['unknown', 'known']) {
        session.emit(
          NostrEvent(
            id: 'delete-$target',
            pubkey: 'author',
            createdAt: 100,
            kind: EventKind.deletion,
            tags: [
              ['h', _channelId],
              ['e', target],
            ],
            content: '',
            sig: '',
          ),
        );
      }
      ownership.complete([_summary(rootId: threadIdRoot, replyCount: 1)]);
      await _pumpEventQueue();
      expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(
        session.queryFilters.where(
          (f) => f.extensions.containsKey('depth_limit'),
        ),
        hasLength(1),
      );
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      expect(
        entries.singleWhere((e) => e.message.id == threadIdRoot).summary,
        isNull,
      );
    },
  );

  for (final source in ['overflow', 'fallback']) {
    for (final outcome in ['recovered', 'exhausted', 'disposed']) {
      test('thread recount retry $source: $outcome', () async {
        final replies = [
          for (var i = 0; i < (source == 'overflow' ? 257 : 1); i++)
            _event(
              id: indexedThreadId('reply-$i'),
              createdAt: 20 + i,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ];
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            if (source == 'fallback') Exception('NIP-CW unavailable'),
            Exception('temporary recount outage'),
            if (outcome == 'recovered') ...[
              if (source == 'overflow') ...[
                replies.take(200).toList(),
                replies.skip(200).toList(),
              ] else
                <NostrEvent>[],
            ] else ...[
              Exception('still unavailable'),
              Exception('still unavailable'),
            ],
          ],
          historyResults: [
            [_event(id: threadIdRoot, createdAt: 10)],
          ],
        );
        final container = _buildContainer(session);
        if (outcome != 'disposed') addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        for (final reply in replies) {
          session.emit(reply);
        }
        await Future<void>.microtask(() {});
        if (source == 'fallback') {
          session.setConnected(false);
          await _pumpEventQueue();
          session.setConnected(true);
        }
        await Future<void>.delayed(const Duration(milliseconds: 300));
        int scans() => session.queryFilters
            .where((f) => f.extensions.containsKey('depth_limit'))
            .length;
        expect(scans(), 1);
        if (outcome == 'disposed') container.dispose();
        await Future<void>.delayed(
          Duration(milliseconds: outcome == 'exhausted' ? 3800 : 800),
        );
        expect(
          scans(),
          outcome == 'disposed'
              ? 1
              : outcome == 'exhausted' || source == 'overflow'
              ? 3
              : 2,
        );
        if (outcome == 'disposed') return;
        final summary = notifier.threadSummaries[threadIdRoot]!;
        if (outcome == 'exhausted') {
          expect(summary.isLowerBound, isTrue);
        } else {
          expect(summary.isLowerBound, isFalse);
          expect(summary.isCountPending, isFalse);
          expect(summary.descendantCount, source == 'overflow' ? 257 : 0);
          if (source == 'fallback') {
            final entries = buildMainTimelineEntries(
              formatTimeline(
                container.read(channelMessagesProvider(_channelId)).value!,
              ),
              relaySummaries: notifier.threadSummaries,
            );
            expect(entries.single.summary, isNull);
          }
        }
      });
    }
  }

  for (final failureFirst in [false, true]) {
    test(
      'failed route query does not fence successful page (failure first: $failureFirst)',
      () async {
        final page = Completer<List<NostrEvent>>();
        final route = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            page.future,
            route.future,
            <NostrEvent>[],
          ],
        );
        final container = ProviderContainer(
          retry: (_, _) => null,
          overrides: [relaySessionProvider.overrideWith(() => session)],
        );
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [
          _event(
            id: 'deleted-offline',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        ]);
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await _pumpEventQueue();
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        container.listen(threadRepliesProvider(args), (_, _) {});
        final failure = expectLater(
          container.read(threadRepliesProvider(args).future),
          throwsException,
        );
        await _pumpEventQueue();
        if (failureFirst) {
          route.completeError(Exception('route query failed'));
          await failure;
        }
        page.complete([_event(id: threadIdRoot, createdAt: 10), _bounds()]);
        await _pumpEventQueue();
        if (!failureFirst) {
          route.completeError(Exception('route query failed'));
          await failure;
        }
        await Future<void>.delayed(const Duration(milliseconds: 300));
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary, isNull);
        expect(notifier.cachedThreadReplyIds(threadIdRoot), isEmpty);
      },
    );
  }

  for (final survives in [false, true]) {
    test(
      'successful reconnect refreshes retained root (survives: $survives)',
      () async {
        final reply = _event(
          id: 'old-reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRetained, '', 'reply'],
          ],
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRetained, createdAt: 10), _bounds()],
            [_event(id: 'newest', createdAt: 200), _bounds()],
            [if (survives) reply],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        await notifier.loadEventsById([threadIdRetained]);
        notifier.cacheCompleteThreadQuery(threadIdRetained, {}, [reply]);
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await Future<void>.delayed(const Duration(milliseconds: 350));
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
        expect(
          notifier.threadSummaries[threadIdRetained]?.descendantCount,
          survives ? 1 : 0,
        );
        expect(
          notifier.threadSummaries[threadIdRetained]?.isCountPending,
          isFalse,
        );
        expect(
          notifier.cachedThreadReplyIds(threadIdRetained),
          survives ? {'old-reply'} : isEmpty,
        );
      },
    );
  }

  for (final phase in ['queued', 'inflight', 'late', 'backoff', 'exhausted']) {
    test('ownership recovery resumes across reconnect: $phase', () async {
      final first = Completer<List<NostrEvent>>();
      final second = Completer<List<NostrEvent>>();
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: threadIdRetained, createdAt: 10),
            _summary(rootId: threadIdRetained, replyCount: 1),
            _bounds(),
          ],
          if (phase == 'backoff')
            Exception('temporary outage')
          else
            first.future,
          if (phase == 'queued') second.future,
          [_event(id: 'newest', createdAt: 200), _bounds()],
          if (phase == 'queued') ...[<NostrEvent>[], <NostrEvent>[]],
          if (phase == 'exhausted') ...[
            Exception('unavailable'),
            Exception('unavailable'),
            Exception('unavailable'),
          ] else
            [_summary(rootId: threadIdRetained, replyCount: 0)],
          if (phase != 'exhausted') <NostrEvent>[],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      await notifier.loadEventsById([threadIdRetained]);
      notifier.cacheCompleteThreadQuery(threadIdRetained, {}, [
        for (var i = 0; i < 257; i++)
          _event(
            id: 'old-reply-$i',
            createdAt: 20 + i,
            extraTags: const [
              ['e', threadIdRetained, '', 'reply'],
            ],
          ),
      ]);

      for (var i = 0; i < (phase == 'queued' ? 3 : 1); i++) {
        session.emit(
          NostrEvent(
            id: 'delete-$i',
            pubkey: 'author',
            createdAt: 100 + i,
            kind: EventKind.deletion,
            tags: [
              ['h', _channelId],
              ['e', 'unknown-$i'],
            ],
            content: '',
            sig: '',
          ),
        );
      }
      await _pumpEventQueue();
      session.setConnected(false);
      await _pumpEventQueue();
      if (phase != 'backoff' && phase != 'late') first.complete([]);
      if (phase == 'queued') second.complete([]);
      await Future<void>.delayed(const Duration(milliseconds: 600));
      int requests() => session.queryFilters
          .where((f) => f.extensions['resolve_thread_roots'] == true)
          .length;
      expect(
        requests(),
        phase == 'queued' ? 2 : 1,
        reason: 'no ownership work runs while disconnected',
      );
      session.setConnected(true);
      await _pumpEventQueue();
      if (phase == 'late') first.complete([]);
      await Future<void>.delayed(
        Duration(milliseconds: phase == 'exhausted' ? 3800 : 400),
      );
      expect(
        requests(),
        phase == 'queued'
            ? 5
            : phase == 'exhausted'
            ? 4
            : 2,
      );
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      final retained = entries.singleWhere(
        (e) => e.message.id == threadIdRetained,
      );
      if (phase == 'exhausted') {
        expect(retained.summary!.isCountPending, isTrue);
      } else {
        expect(
          retained.summary,
          isNull,
          reason: 'the off-window retained root is reconciled',
        );
      }
    });
  }

  for (final querySucceeds in [false, true]) {
    test(
      'skipped ownership response preserves uncertainty (query succeeds: $querySucceeds)',
      () async {
        final ownership = Completer<List<NostrEvent>>();
        final threadQuery = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: threadIdRoot, createdAt: 10),
              _summary(rootId: threadIdRoot, replyCount: 1),
              _bounds(),
            ],
            ownership.future,
            threadQuery.future,
          ],
        );
        final container = ProviderContainer(
          retry: (_, _) => null,
          overrides: [relaySessionProvider.overrideWith(() => session)],
        );
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        session.emit(
          NostrEvent(
            id: 'delete-unknown',
            pubkey: 'author',
            createdAt: 100,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', 'unknown'],
            ],
            content: '',
            sig: '',
          ),
        );
        await Future<void>.microtask(() {});
        const args = ThreadRepliesArgs(
          channelId: _channelId,
          rootId: threadIdRoot,
        );
        container.listen(threadRepliesProvider(args), (_, _) {});
        final result = container.read(threadRepliesProvider(args).future);
        await _pumpEventQueue();
        ownership.complete([_summary(rootId: threadIdRoot, replyCount: 0)]);
        await _pumpEventQueue();
        expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isTrue);
        if (querySucceeds) {
          threadQuery.complete([]);
          await result;
        } else {
          final failure = expectLater(result, throwsException);
          threadQuery.completeError(Exception('newer query failed'));
          await failure;
        }
        await _pumpEventQueue();
        expect(
          notifier.threadSummaries[threadIdRoot]!.isCountPending,
          !querySucceeds,
        );
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        if (querySucceeds) {
          expect(entries.single.summary, isNull);
        } else {
          expect(entries.single.summary!.isCountPending, isTrue);
        }
      },
    );
  }

  for (final outcome in ['recovered', 'exhausted', 'disposed']) {
    test('deletion ownership retries are bounded: $outcome', () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: threadIdRoot, createdAt: 10),
            _summary(rootId: threadIdRoot, replyCount: 1),
            _bounds(),
          ],
          Exception('temporary outage'),
          if (outcome == 'recovered')
            [_summary(rootId: threadIdRoot, replyCount: 0)]
          else ...[
            Exception('still unavailable'),
            Exception('still unavailable'),
          ],
        ],
      );
      final container = _buildContainer(session);
      if (outcome != 'disposed') addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      final deletion = NostrEvent(
        id: 'delete-unknown',
        pubkey: 'author',
        createdAt: 100,
        kind: EventKind.deletion,
        tags: const [
          ['h', _channelId],
          ['e', 'unknown'],
        ],
        content: '',
        sig: '',
      );
      session.emit(deletion);
      await _pumpEventQueue();
      int requests() => session.queryFilters
          .where((f) => f.extensions['resolve_thread_roots'] == true)
          .length;
      expect(requests(), 1);
      expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isTrue);
      // A replay is deduplicated, but must not prevent the scheduled recovery.
      session.emit(deletion);
      if (outcome == 'disposed') container.dispose();
      await Future<void>.delayed(
        Duration(milliseconds: outcome == 'exhausted' ? 3800 : 800),
      );
      expect(requests(), switch (outcome) {
        'recovered' => 2,
        'disposed' => 1,
        _ => 3,
      });
      if (outcome == 'recovered') {
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary, isNull);
        expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isFalse);
      } else if (outcome == 'exhausted') {
        expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isTrue);
      }
    });
  }

  for (final count in [150, 300]) {
    test(
      'large deletion event queues $count targets within shared bounds',
      () async {
        final first = Completer<List<NostrEvent>>();
        final second = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: threadIdRoot, createdAt: 10),
              _summary(rootId: threadIdRoot, replyCount: 1),
              _bounds(),
            ],
            first.future,
            second.future,
            for (var i = 2; i < count; i++)
              i == count - 1
                  ? [_summary(rootId: threadIdRoot, replyCount: 0)]
                  : <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        final deletion = NostrEvent(
          id: 'large-delete',
          pubkey: 'author',
          createdAt: 100,
          kind: EventKind.deletion,
          tags: [
            ['h', _channelId],
            for (var i = 0; i < count; i++) ['e', 'unknown-$i'],
          ],
          content: '',
          sig: '',
        );
        session.emit(deletion);
        int requests() => session.queryFilters
            .where((f) => f.extensions['resolve_thread_roots'] == true)
            .length;
        await _pumpEventQueue();
        expect(requests(), 2);
        first.complete([]);
        second.complete([]);
        await _pumpEventQueue();
        expect(requests(), count);
        if (count == 150) {
          expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
          final entries = buildMainTimelineEntries(
            formatTimeline(
              container.read(channelMessagesProvider(_channelId)).value!,
            ),
            relaySummaries: notifier.threadSummaries,
          );
          expect(entries.single.summary, isNull);
        } else {
          expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
          expect(
            notifier.threadSummaries[threadIdRoot]!.isCountPending,
            isFalse,
          );
          session.emit(deletion);
          await _pumpEventQueue();
          expect(
            requests(),
            count,
            reason: 'admitted targets stay deduplicated',
          );
        }
      },
    );
  }

  test('deferred ownership keeps its original evidence version', () async {
    final first = Completer<List<NostrEvent>>();
    final second = Completer<List<NostrEvent>>();
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: threadIdRoot, createdAt: 10),
          _summary(rootId: threadIdRoot, replyCount: 1),
          _bounds(),
        ],
        first.future,
        second.future,
        for (var i = 2; i < 258; i++) <NostrEvent>[],
        [_summary(rootId: threadIdRoot, replyCount: 0)],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    session.emit(
      NostrEvent(
        id: 'large-delete',
        pubkey: 'author',
        createdAt: 100,
        kind: EventKind.deletion,
        tags: [
          ['h', _channelId],
          for (var i = 0; i < 259; i++) ['e', 'unknown-$i'],
        ],
        content: '',
        sig: '',
      ),
    );
    session.emit(_summary(rootId: threadIdRoot, replyCount: 1));
    first.complete([]);
    second.complete([]);
    await _pumpEventQueue();
    expect(
      session.queryFilters.where(
        (f) => f.extensions['resolve_thread_roots'] == true,
      ),
      hasLength(259),
    );
    final summary = container
        .read(channelMessagesProvider(_channelId).notifier)
        .threadSummaries[threadIdRoot]!;
    expect(summary.descendantCount, 1);
    expect(summary.isCountPending, isFalse);
  });

  for (final disposeEarly in [false, true]) {
    test(
      'ownership recovery bounds deletion bursts (dispose: $disposeEarly)',
      () async {
        final first = Completer<List<NostrEvent>>();
        final second = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: threadIdRoot, createdAt: 10),
              _summary(rootId: threadIdRoot, replyCount: 1),
              _bounds(),
            ],
            first.future,
            second.future,
            for (var i = 0; i < 298; i++) <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        if (!disposeEarly) addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        for (var i = 0; i < 300; i++) {
          session.emit(
            NostrEvent(
              id: 'delete-$i',
              pubkey: 'author',
              createdAt: 100 + i,
              kind: EventKind.deletion,
              tags: [
                ['h', _channelId],
                ['e', 'unknown-$i'],
              ],
              content: '',
              sig: '',
            ),
          );
        }
        int requests() => session.queryFilters
            .where((f) => f.extensions['resolve_thread_roots'] == true)
            .length;
        await _pumpEventQueue();
        expect(
          requests(),
          2,
          reason: 'requests share one concurrency budget across events',
        );
        if (disposeEarly) container.dispose();
        first.complete([]);
        second.complete([]);
        await _pumpEventQueue();
        expect(
          requests(),
          disposeEarly ? 2 : 300,
          reason: 'deferred targets drain only while mounted',
        );
        if (!disposeEarly) {
          expect(
            notifier.threadSummaries[threadIdRoot]!.isCountPending,
            isTrue,
          );
          session.emit(_summary(rootId: threadIdRoot, replyCount: 1));
          await Future<void>.microtask(() {});
          expect(
            notifier.threadSummaries[threadIdRoot]!.isCountPending,
            isFalse,
          );
        }
      },
    );
  }

  for (final newestFirst in [false, true]) {
    test(
      'overlapping deletion lookups preserve start order (newest first: $newestFirst)',
      () async {
        final first = Completer<List<NostrEvent>>();
        final second = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              for (final id in [threadIdOwner, threadIdUnrelated]) ...[
                _event(id: id, createdAt: 10),
                _summary(rootId: id, replyCount: 2),
              ],
              _bounds(),
            ],
            first.future,
            second.future,
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        for (var i = 0; i < 2; i++) {
          session.emit(
            NostrEvent(
              id: 'delete-$i',
              pubkey: 'author',
              createdAt: 100 + i,
              kind: EventKind.deletion,
              tags: [
                ['h', _channelId],
                ['e', 'unknown-$i'],
              ],
              content: '',
              sig: '',
            ),
          );
        }
        await _pumpEventQueue();
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          isTrue,
        );
        if (newestFirst) {
          second.complete([_summary(rootId: threadIdOwner, replyCount: 0)]);
        } else {
          first.complete([_summary(rootId: threadIdOwner, replyCount: 1)]);
        }
        await _pumpEventQueue();
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          isTrue,
        );
        if (newestFirst) {
          first.complete([_summary(rootId: threadIdOwner, replyCount: 1)]);
        } else {
          second.complete([_summary(rootId: threadIdOwner, replyCount: 0)]);
        }
        await _pumpEventQueue();
        expect(notifier.threadSummaries[threadIdOwner]!.descendantCount, 0);
        expect(notifier.threadSummaries[threadIdUnrelated]!.descendantCount, 2);
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          isFalse,
        );
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isLowerBound,
          isFalse,
        );
        expect(
          notifier.threadSummaries[threadIdOwner]!.isCountPending,
          isFalse,
        );
      },
    );
  }

  for (final secondResolves in [true, false]) {
    test(
      'multi-target deletion correlates shared roots (second resolves: $secondResolves)',
      () async {
        final first = Completer<List<NostrEvent>>();
        final second = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              for (final id in [threadIdOwner, threadIdUnrelated]) ...[
                _event(id: id, createdAt: 10),
                _summary(rootId: id, replyCount: 2),
              ],
              _bounds(),
            ],
            first.future,
            second.future,
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        session.emit(
          NostrEvent(
            id: 'multi-delete',
            pubkey: 'author',
            createdAt: 100,
            kind: EventKind.nip29DeleteEvent,
            tags: const [
              ['h', _channelId],
              ['e', 'first-target'],
              ['e', 'second-target'],
            ],
            content: '',
            sig: '',
          ),
        );
        await _pumpEventQueue();
        first.complete([_summary(rootId: threadIdOwner, replyCount: 1)]);
        await _pumpEventQueue();
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          isTrue,
          reason: 'the queued sibling still has unresolved ownership',
        );
        expect(notifier.threadSummaries[threadIdOwner]!.isCountPending, isTrue);
        second.complete(
          secondResolves
              ? [_summary(rootId: threadIdOwner, replyCount: 0)]
              : [],
        );
        await _pumpEventQueue();
        expect(notifier.threadSummaries[threadIdUnrelated]!.descendantCount, 2);
        expect(
          notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
          !secondResolves,
        );
        expect(
          notifier.threadSummaries[threadIdOwner]!.descendantCount,
          secondResolves ? 0 : 1,
        );
        final requests = session.queryFilters.where(
          (f) => f.extensions['resolve_thread_roots'] == true,
        );
        expect(requests.map((f) => f.ids!.single), [
          'first-target',
          'second-target',
        ]);
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries.singleWhere((e) => e.message.id == threadIdOwner).summary ==
              null,
          secondResolves,
        );
      },
    );
  }

  test(
    'failed overlapping ownership lookup keeps uncertainty until fresh summary',
    () async {
      final first = Completer<List<NostrEvent>>();
      final second = Completer<List<NostrEvent>>();
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            for (final id in [threadIdOwner, threadIdUnrelated]) ...[
              _event(id: id, createdAt: 10),
              _summary(rootId: id, replyCount: 2),
            ],
            _bounds(),
          ],
          first.future,
          second.future,
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (var i = 0; i < 2; i++) {
        session.emit(
          NostrEvent(
            id: 'delete-$i',
            pubkey: 'author',
            createdAt: 100 + i,
            kind: EventKind.deletion,
            tags: [
              ['h', _channelId],
              ['e', 'unknown-$i'],
            ],
            content: '',
            sig: '',
          ),
        );
      }
      first.completeError(Exception('ownership unavailable'));
      await _pumpEventQueue();
      second.complete([_summary(rootId: threadIdOwner, replyCount: 0)]);
      await _pumpEventQueue();
      expect(notifier.threadSummaries[threadIdOwner]!.descendantCount, 0);
      expect(
        notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
        isTrue,
      );
      session.emit(_summary(rootId: threadIdUnrelated, replyCount: 2));
      await Future<void>.microtask(() {});
      expect(
        notifier.threadSummaries[threadIdUnrelated]!.isCountPending,
        isFalse,
      );
      expect(
        notifier.threadSummaries[threadIdUnrelated]!.isLowerBound,
        isFalse,
      );
    },
  );

  test(
    'unscoped deletion evidence requires a matching queried target',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      for (final kind in [EventKind.deletion, EventKind.nip29DeleteEvent]) {
        final deletion = NostrEvent(
          id: 'delete-$kind',
          pubkey: 'author',
          createdAt: 30,
          kind: kind,
          tags: const [
            ['e', 'other-target'],
          ],
          content: '',
          sig: '',
        );
        expect(
          () => notifier.cacheThreadDeletions(
            [deletion],
            scopedTargetIds: {'queried-target'},
          ),
          throwsStateError,
        );
      }
    },
  );

  for (final survives in [false, true]) {
    test(
      'initial page reconciles earlier outer evidence (survives: $survives)',
      () async {
        final page = Completer<List<NostrEvent>>();
        final broadcast = _event(
          id: threadIdBroadcast,
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'root'],
            ['e', threadIdRoot, '', 'reply'],
            ['broadcast', '1'],
          ],
        );
        final outer = _summary(
          rootId: threadIdRoot,
          replyCount: 1,
          descendantCount: survives ? 2 : 1,
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            page.future,
            [outer],
            [
              broadcast,
              if (survives)
                _event(
                  id: 'survivor',
                  createdAt: 30,
                  extraTags: const [
                    ['e', threadIdRoot, '', 'root'],
                    ['e', threadIdBroadcast, '', 'reply'],
                  ],
                ),
            ],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        session.emit(outer);
        session.emit(
          NostrEvent(
            id: 'delete-child',
            pubkey: 'author',
            createdAt: 40,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', 'deleted-child'],
            ],
            content: '',
            sig: '',
          ),
        );
        await _pumpEventQueue();
        expect(
          session.queryFilters.where(
            (f) => f.extensions['resolve_thread_roots'] == true,
          ),
          hasLength(1),
        );
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          isEmpty,
        );
        page.complete([
          broadcast,
          _summary(
            rootId: threadIdBroadcast,
            replyCount: survives ? 2 : 1,
            descendantCount: 0,
          ),
          _bounds(),
        ]);
        await Future<void>.delayed(const Duration(milliseconds: 350));
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        final events = container
            .read(channelMessagesProvider(_channelId))
            .value!;
        expect(events.any((e) => e.id == threadIdRoot), isFalse);
        final entries = buildMainTimelineEntries(
          formatTimeline(events),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((e) => e.message.id == threadIdBroadcast)
              .summary
              ?.replyCount,
          survives ? 1 : null,
        );
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );
  }

  test(
    'unchanged outer evidence does not repeat an exact nested recount',
    () async {
      final broadcast = _event(
        id: threadIdBroadcast,
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'root'],
          ['e', threadIdRoot, '', 'reply'],
          ['broadcast', '1'],
        ],
      );
      final child = _event(
        id: 'child',
        createdAt: 30,
        extraTags: const [
          ['e', threadIdRoot, '', 'root'],
          ['e', threadIdBroadcast, '', 'reply'],
        ],
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            broadcast,
            _event(id: threadIdRoot, createdAt: 10),
            _summary(
              rootId: threadIdBroadcast,
              replyCount: 1,
              descendantCount: 0,
            ),
            _bounds(),
          ],
          [broadcast, child],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      session.emit(
        _summary(rootId: threadIdRoot, replyCount: 1, descendantCount: 2),
      );
      await Future<void>.delayed(const Duration(milliseconds: 350));
      expect(notifier.threadSummaries[threadIdBroadcast]?.replyCount, 1);
      for (var i = 0; i < 3; i++) {
        session.emit(
          _summary(
            rootId: threadIdRoot,
            replyCount: 1,
            descendantCount: 2,
            createdAt: 40 + i,
          ),
        );
        await Future<void>.delayed(const Duration(milliseconds: 250));
      }
      expect(
        session.queryFilters.where(
          (f) => f.extensions.containsKey('depth_limit'),
        ),
        hasLength(1),
      );
      expect(
        notifier.threadSummaries[threadIdBroadcast]?.isCountPending,
        isFalse,
      );
    },
  );

  for (final lookupFails in [false, true]) {
    test(
      'direct-only broadcast deletion stays uncertain (lookup fails: $lookupFails)',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(
                id: threadIdBroadcast,
                createdAt: 20,
                extraTags: const [
                  ['e', threadIdRoot, '', 'root'],
                  ['e', threadIdRoot, '', 'reply'],
                  ['broadcast', '1'],
                ],
              ),
              _summary(
                rootId: threadIdBroadcast,
                replyCount: 1,
                descendantCount: 0,
              ),
              _bounds(),
            ],
            if (lookupFails)
              for (var i = 0; i < 3; i++) Exception('ownership unavailable')
            else
              <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        session.emit(
          NostrEvent(
            id: 'delete-evicted-child',
            pubkey: 'author',
            createdAt: 30,
            kind: EventKind.deletion,
            tags: const [
              ['h', _channelId],
              ['e', 'evicted-child'],
            ],
            content: '',
            sig: 'sig',
          ),
        );
        await Future<void>.microtask(() {});
        expect(
          notifier.threadSummaries[threadIdBroadcast]?.isCountPending,
          isTrue,
        );
        await Future<void>.delayed(
          Duration(milliseconds: lookupFails ? 1800 : 50),
        );
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary?.isCountPending, isTrue);
        expect(entries.single.summary?.isLowerBound, isTrue);
        expect(
          session.queryFilters.where(
            (f) => f.extensions['resolve_thread_roots'] == true,
          ),
          hasLength(lookupFails ? 3 : 1),
        );
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          isEmpty,
        );
      },
    );
  }

  for (final rootVisible in [false, true]) {
    for (final source in ['known', 'owner', 'live']) {
      for (final survives in [false, true]) {
        test(
          'nested deletion reconciles broadcast summary (root visible: $rootVisible, source: $source, survives: $survives)',
          () async {
            final broadcast = _event(
              id: threadIdBroadcast,
              createdAt: 20,
              extraTags: const [
                ['e', threadIdRoot, '', 'root'],
                ['e', threadIdRoot, '', 'reply'],
                ['broadcast', '1'],
              ],
            );
            NostrEvent child(String id) => _event(
              id: id,
              createdAt: 30,
              extraTags: const [
                ['e', threadIdRoot, '', 'root'],
                ['e', threadIdBroadcast, '', 'reply'],
              ],
            );
            final session = _RecordingRelaySessionNotifier(
              queryResults: [
                [
                  broadcast,
                  if (rootVisible) _event(id: threadIdRoot, createdAt: 10),
                  if (rootVisible)
                    _summary(
                      rootId: threadIdRoot,
                      replyCount: 1,
                      descendantCount: survives ? 3 : 2,
                    ),
                  _summary(
                    rootId: threadIdBroadcast,
                    replyCount: survives ? 2 : 1,
                    descendantCount: 0,
                  ),
                  _bounds(),
                ],
                if (source == 'owner')
                  [
                    _summary(
                      rootId: threadIdRoot,
                      replyCount: survives ? 2 : 1,
                    ),
                  ],
                [broadcast, if (survives) child('survivor')],
              ],
            );
            final container = _buildContainer(session);
            addTearDown(container.dispose);
            container.listen(channelMessagesProvider(_channelId), (_, _) {});
            await _pumpEventQueue();
            final notifier = container.read(
              channelMessagesProvider(_channelId).notifier,
            );
            if (source == 'known') {
              notifier.cacheConfirmedThreadReplies([child('deleted-child')]);
            }
            expect(
              container
                  .read(channelMessagesProvider(_channelId))
                  .value!
                  .any((e) => e.id == threadIdRoot),
              rootVisible,
            );
            session.emit(
              source == 'live'
                  ? _summary(
                      rootId: threadIdRoot,
                      replyCount: 1,
                      descendantCount: survives ? 2 : 1,
                    )
                  : NostrEvent(
                      id: 'delete-child',
                      pubkey: 'author',
                      createdAt: 40,
                      kind: EventKind.deletion,
                      tags: const [
                        ['h', _channelId],
                        ['e', 'deleted-child'],
                      ],
                      content: '',
                      sig: '',
                    ),
            );
            await Future<void>.delayed(const Duration(milliseconds: 350));
            expect(
              session.queryFilters.where(
                (f) => f.extensions.containsKey('depth_limit'),
              ),
              hasLength(1),
            );
            final entries = buildMainTimelineEntries(
              formatTimeline(
                container.read(channelMessagesProvider(_channelId)).value!,
              ),
              relaySummaries: notifier.threadSummaries,
            );
            expect(
              entries
                  .singleWhere((e) => e.message.id == threadIdBroadcast)
                  .summary
                  ?.replyCount,
              survives ? 1 : null,
            );
          },
        );
      }
    }
  }

  for (final fails in [false, true]) {
    test('nested broadcast recount remains honest (fails: $fails)', () async {
      final recount = Completer<List<NostrEvent>>();
      final broadcast = _event(
        id: threadIdBroadcast,
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'root'],
          ['e', threadIdRoot, '', 'reply'],
          ['broadcast', '1'],
        ],
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            broadcast,
            _event(id: threadIdRoot, createdAt: 10),
            _summary(rootId: threadIdRoot, replyCount: 1, descendantCount: 2),
            _summary(
              rootId: threadIdBroadcast,
              replyCount: 1,
              descendantCount: 0,
            ),
            _bounds(),
          ],
          recount.future,
          if (fails) ...[Exception('offline'), Exception('offline')],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      // The deleted child was evicted. Only the outer-root update is delivered.
      session.emit(
        _summary(rootId: threadIdRoot, replyCount: 1, descendantCount: 1),
      );
      await Future<void>.microtask(() {});
      expect(
        notifier.threadSummaries[threadIdBroadcast]!.isCountPending,
        isTrue,
      );
      expect(notifier.threadSummaries[threadIdBroadcast]!.isLowerBound, isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 300));
      if (fails) {
        recount.completeError(Exception('offline'));
      } else {
        recount.complete([broadcast]);
      }
      await Future<void>.delayed(Duration(milliseconds: fails ? 2000 : 100));
      final entries = buildMainTimelineEntries(
        formatTimeline(
          container.read(channelMessagesProvider(_channelId)).value!,
        ),
        relaySummaries: notifier.threadSummaries,
      );
      final summary = entries
          .singleWhere((e) => e.message.id == threadIdBroadcast)
          .summary;
      if (fails) {
        expect(summary!.isCountPending, isTrue);
        expect(summary.isLowerBound, isTrue);
      } else {
        expect(summary, isNull);
        expect(
          notifier.threadSummaries[threadIdBroadcast]!.isCountPending,
          isFalse,
        );
      }
      expect(
        session.queryFilters.where(
          (f) => f.extensions.containsKey('depth_limit'),
        ),
        hasLength(fails ? 3 : 1),
      );
    });
  }

  test('deleted-target metadata disables only the owning empty root', () async {
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          for (final id in [threadIdOwner, threadIdUnrelated]) ...[
            _event(id: id, createdAt: 10),
            _summary(rootId: id, replyCount: 1),
          ],
          _bounds(),
        ],
        _DeletedTargetSummaryResponse(
          _summary(rootId: threadIdOwner, replyCount: 0),
        ),
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    session.emit(
      NostrEvent(
        id: 'delete',
        pubkey: 'author',
        createdAt: 100,
        kind: EventKind.deletion,
        tags: const [
          ['h', _channelId],
          ['e', 'unknown'],
        ],
        content: '',
        sig: '',
      ),
    );
    await Future<void>.delayed(const Duration(milliseconds: 300));
    final scans = session.queryFilters
        .where((filter) => filter.extensions.containsKey('depth_limit'))
        .toList();
    expect(scans, isEmpty);
    final summaries = container
        .read(channelMessagesProvider(_channelId).notifier)
        .threadSummaries;
    expect(summaries[threadIdOwner]?.descendantCount, 0);
    expect(summaries[threadIdUnrelated]?.descendantCount, 1);
    expect(summaries[threadIdUnrelated]?.isCountPending, isFalse);
    expect(summaries[threadIdUnrelated]?.isLowerBound, isFalse);
    final entries = buildMainTimelineEntries(
      formatTimeline(
        container.read(channelMessagesProvider(_channelId)).value!,
      ),
      relaySummaries: summaries,
    );
    expect(
      entries.singleWhere((entry) => entry.message.id == threadIdOwner).summary,
      isNull,
    );
    expect(
      entries
          .singleWhere((entry) => entry.message.id == threadIdUnrelated)
          .summary
          ?.replyCount,
      1,
    );
  });

  for (final recountFirst in [false, true]) {
    test(
      'pagination cannot revive a rejected live summary (recount first: $recountFirst)',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: 'newest', createdAt: 100),
              _bounds(hasMore: true, cursorCreatedAt: 100, cursorId: 'newest'),
            ],
            if (recountFirst) <NostrEvent>[],
            [
              _event(id: threadIdOldDashRoot, createdAt: 10),
              _bounds(dTag: '${_channelId.toLowerCase()}:100:newest'),
            ],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        final load = notifier.loadEventsById([threadIdOldDashRoot]);
        session.completeTargetHistory([
          _event(id: threadIdOldDashRoot, createdAt: 10),
        ]);
        await load;
        notifier.cacheCompleteThreadQuery(threadIdOldDashRoot, {}, []);
        session.emit(_summary(rootId: threadIdOldDashRoot, replyCount: 1));
        expect(
          notifier.threadSummaries[threadIdOldDashRoot]!.descendantCount,
          0,
        );
        if (recountFirst) {
          await Future<void>.delayed(const Duration(milliseconds: 300));
          expect(
            session.queryFilters.where(
              (f) => f.extensions.containsKey('depth_limit'),
            ),
            hasLength(1),
          );
          expect(
            notifier.threadSummaries[threadIdOldDashRoot]!.descendantCount,
            0,
          );
        }
        expect(await notifier.fetchOlder(), isTrue);
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((e) => e.message.id == threadIdOldDashRoot)
              .summary,
          isNull,
        );
      },
    );
  }

  for (final newReplyExists in [false, true]) {
    test(
      'live summary after empty older page is reconciled (new reply: $newReplyExists)',
      () async {
        final recount = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: 'newest', createdAt: 100),
              _bounds(hasMore: true, cursorCreatedAt: 100, cursorId: 'newest'),
            ],
            [
              _event(id: threadIdRoot, createdAt: 10),
              _bounds(dTag: '${_channelId.toLowerCase()}:100:newest'),
            ],
            recount.future,
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        expect(await notifier.fetchOlder(), isTrue);
        session.emit(_summary(rootId: threadIdRoot, replyCount: 1));
        await Future<void>.microtask(() {});
        expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
        recount.complete([
          if (newReplyExists)
            _event(
              id: 'new-reply',
              createdAt: 30,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ]);
        await _pumpEventQueue();
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries
              .singleWhere((e) => e.message.id == threadIdRoot)
              .summary
              ?.replyCount,
          newReplyExists ? 1 : null,
        );
      },
    );
  }

  for (final newReplyExists in [false, true]) {
    test(
      'live summary after empty scan is reconciled (new reply: $newReplyExists)',
      () async {
        final recount = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            recount.future,
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, []);
        session.emit(_summary(rootId: threadIdRoot, replyCount: 1));
        expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
        recount.complete([
          if (newReplyExists)
            _event(
              id: 'new-reply',
              createdAt: 30,
              extraTags: const [
                ['e', threadIdRoot, '', 'reply'],
              ],
            ),
        ]);
        await _pumpEventQueue();
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(entries.single.summary?.replyCount, newReplyExists ? 1 : null);
      },
    );
  }

  for (final stillExists in [false, true]) {
    test(
      'live summary reconciles contradictory cached replies (exists: $stillExists)',
      () async {
        final reply = _event(
          id: 'cached-reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            stillExists ? [reply] : <NostrEvent>[],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [reply]);
        session.emit(_summary(rootId: threadIdRoot, replyCount: 0));
        await Future<void>.delayed(const Duration(milliseconds: 300));
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries.singleWhere((e) => e.message.id == threadIdRoot).summary ==
              null,
          !stillExists,
        );
        expect(
          notifier.cachedThreadReplyIds(threadIdRoot).contains('cached-reply'),
          stillExists,
        );
        expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isFalse);
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );
  }

  for (final stillExists in [false, true]) {
    test(
      'WebSocket fallback recounts payload-only roots (exists: $stillExists)',
      () async {
        final reply = _event(
          id: 'live-reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            Exception('NIP-CW unavailable'),
            stillExists ? [reply] : <NostrEvent>[],
          ],
          historyResults: [
            [_event(id: threadIdRoot, createdAt: 10)],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        session.emit(reply);
        await Future<void>.microtask(() {});
        expect(
          notifier.threadSummaries,
          isEmpty,
          reason: 'only reply payloads supply the initial badge',
        );
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await Future<void>.delayed(const Duration(milliseconds: 300));
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        expect(
          entries.singleWhere((e) => e.message.id == threadIdRoot).summary ==
              null,
          !stillExists,
        );
        expect(
          notifier.cachedThreadReplyIds(threadIdRoot).contains('live-reply'),
          stillExists,
        );
        expect(
          session.queryFilters.where(
            (f) => f.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );
  }

  test('fallback global eviction preserves another root summary', () async {
    final reply = _event(
      id: 'old-reply',
      createdAt: 20,
      extraTags: const [
        ['e', threadIdOldDashRoot, '', 'reply'],
      ],
    );
    final recount = Completer<List<NostrEvent>>();
    final session = _RecordingRelaySessionNotifier(
      queryResults: [Exception('NIP-CW unavailable'), recount.future],
      historyResults: [
        [
          _event(id: threadIdOldDashRoot, createdAt: 10),
          reply,
          for (var i = 0; i < 16; i++)
            _event(id: indexedThreadId('other-$i'), createdAt: 10),
        ],
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    for (var i = 0; i < 2048; i++) {
      session.emit(
        _event(
          id: 'new-$i',
          createdAt: 100 + i,
          extraTags: [
            ['e', indexedThreadId('other-${i ~/ 128}'), '', 'reply'],
          ],
        ),
      );
    }
    await Future<void>.microtask(() {});
    expect(notifier.cachedThreadReplyIds(threadIdOldDashRoot), isEmpty);
    final entries = buildMainTimelineEntries(
      formatTimeline(
        container.read(channelMessagesProvider(_channelId)).value!,
      ),
      relaySummaries: notifier.threadSummaries,
    );
    expect(
      entries
          .singleWhere((e) => e.message.id == threadIdOldDashRoot)
          .summary
          ?.replyCount,
      1,
    );
    await Future<void>.delayed(const Duration(milliseconds: 300));
    final scans = session.queryFilters.where(
      (f) => f.extensions.containsKey('depth_limit'),
    );
    expect(scans, hasLength(1));
    expect(scans.single.tags['#e'], [threadIdOldDashRoot]);
    recount.complete([reply]);
    await _pumpEventQueue();
    expect(notifier.threadSummaries[threadIdOldDashRoot]?.descendantCount, 1);
    expect(
      notifier.threadSummaries[threadIdOldDashRoot]?.isLowerBound,
      isFalse,
    );
  });

  for (final fromHistory in [false, true]) {
    for (final survives in [false, true]) {
      test(
        'fallback reply snapshot reconciles (history: $fromHistory, survives: $survives)',
        () async {
          final reply = _event(
            id: 'fallback-reply',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          );
          final scan = Completer<List<NostrEvent>>();
          final session = _RecordingRelaySessionNotifier(
            queryResults: [Exception('NIP-CW unavailable'), scan.future],
            historyResults: [
              [_event(id: threadIdRoot, createdAt: 10), if (fromHistory) reply],
            ],
          );
          final container = _buildContainer(session);
          addTearDown(container.dispose);
          container.listen(channelMessagesProvider(_channelId), (_, _) {});
          await _pumpEventQueue();
          if (!fromHistory) {
            session.emit(reply);
            await Future<void>.microtask(() {});
          }
          final notifier = container.read(
            channelMessagesProvider(_channelId).notifier,
          );
          const args = ThreadRepliesArgs(
            channelId: _channelId,
            rootId: threadIdRoot,
          );
          container.listen(threadRepliesProvider(args), (_, _) {});
          final result = container.read(threadRepliesProvider(args).future);
          scan.complete([if (survives) reply]);
          await result;
          final events = container
              .read(channelMessagesProvider(_channelId))
              .value!;
          expect(events.any((e) => e.id == reply.id), survives);
          final entries = buildMainTimelineEntries(
            formatTimeline(events),
            relaySummaries: notifier.threadSummaries,
          );
          expect(
            entries
                .singleWhere((e) => e.message.id == threadIdRoot)
                .summary
                ?.replyCount,
            survives ? 1 : null,
          );
          expect(
            notifier.cachedThreadReplyIds(threadIdRoot).contains(reply.id),
            survives,
          );
        },
      );
    }
  }

  for (final outcome in ['deleted', 'surviving', 'unavailable']) {
    test(
      'WebSocket fallback reconciles cached thread truth: $outcome',
      () async {
        final reply = _event(
          id: 'cached-reply',
          createdAt: 20,
          extraTags: const [
            ['e', threadIdRoot, '', 'reply'],
          ],
        );
        final recount = Completer<List<NostrEvent>>();
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [_event(id: threadIdRoot, createdAt: 10), _bounds()],
            Exception('NIP-CW unavailable'),
            recount.future,
          ],
          historyResults: [
            [_event(id: threadIdRoot, createdAt: 10)],
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [reply]);
        session.setConnected(false);
        await _pumpEventQueue();
        session.setConnected(true);
        await _pumpEventQueue();
        if (outcome != 'deleted') {
          expect(
            notifier.threadSummaries[threadIdRoot]!.isCountPending,
            isTrue,
          );
        }
        await Future<void>.delayed(const Duration(milliseconds: 250));
        if (outcome == 'unavailable') {
          recount.completeError(Exception('thread query unavailable'));
        } else {
          recount.complete(outcome == 'deleted' ? [] : [reply]);
        }
        await _pumpEventQueue();
        final entries = buildMainTimelineEntries(
          formatTimeline(
            container.read(channelMessagesProvider(_channelId)).value!,
          ),
          relaySummaries: notifier.threadSummaries,
        );
        final summary = entries
            .singleWhere((entry) => entry.message.id == threadIdRoot)
            .summary;
        if (outcome == 'deleted') {
          expect(summary, isNull);
          expect(notifier.cachedThreadReplyIds(threadIdRoot), isEmpty);
        } else {
          expect(summary, isNotNull);
          expect(summary!.replyCount, 1);
          expect(
            notifier.threadSummaries[threadIdRoot]!.isCountPending,
            outcome == 'unavailable',
          );
        }
        await Future<void>.delayed(const Duration(milliseconds: 250));
        expect(
          session.queryFilters.where(
            (filter) => filter.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );
  }

  test(
    'slow fallback history cannot supersede a newer complete thread query',
    () async {
      final reply = _event(
        id: 'cached-reply',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [_event(id: threadIdRoot, createdAt: 10), _bounds()],
          Exception('NIP-CW unavailable'),
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);
      container.listen(channelMessagesProvider(_channelId), (_, _) {});
      await _pumpEventQueue();
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      notifier.cacheCompleteThreadQuery(threadIdRoot, {}, [reply]);
      session.setConnected(false);
      await _pumpEventQueue();
      session.setConnected(true);
      await _pumpEventQueue();
      final snapshot = notifier.cachedThreadReplyIds(threadIdRoot);
      final version = notifier.beginThreadQuery(threadIdRoot);
      notifier.cacheCompleteThreadQuery(
        threadIdRoot,
        snapshot,
        [],
        queryVersion: version,
      );
      session.completeHistory([_event(id: threadIdRoot, createdAt: 10)]);
      await Future<void>.delayed(const Duration(milliseconds: 300));
      expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 0);
      expect(notifier.threadSummaries[threadIdRoot]!.isCountPending, isFalse);
      expect(
        session.queryFilters.where(
          (f) => f.extensions.containsKey('depth_limit'),
        ),
        isEmpty,
      );
    },
  );

  test('reconnect pruning preserves duplicate deletion idempotence', () async {
    final survivor = _event(
      id: 'survivor',
      createdAt: 21,
      extraTags: const [
        ['e', threadIdRoot, '', 'reply'],
      ],
    );
    final session = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: threadIdRoot, createdAt: 10),
          _summary(rootId: threadIdRoot, replyCount: 2),
          _bounds(),
        ],
        [survivor],
        [
          _event(id: threadIdRoot, createdAt: 10),
          // A new reply arrived while disconnected; its payload is not cached.
          _summary(rootId: threadIdRoot, replyCount: 2),
          _bounds(),
        ],
        Exception('recount unavailable'),
      ],
    );
    final container = _buildContainer(session);
    addTearDown(container.dispose);
    container.listen(channelMessagesProvider(_channelId), (_, _) {});
    await _pumpEventQueue();
    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    notifier.cacheConfirmedThreadReplies([
      _event(
        id: 'target',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      ),
    ]);
    NostrEvent deletion(int kind) => NostrEvent(
      id: 'delete-$kind',
      pubkey: 'author',
      createdAt: 100,
      kind: kind,
      tags: const [
        ['h', _channelId],
        ['e', 'target'],
      ],
      content: '',
      sig: '',
    );
    final snapshot = notifier.cachedThreadReplyIds(threadIdRoot);
    session.emit(deletion(EventKind.deletion));
    await Future<void>.microtask(() {});
    final queryVersion = notifier.beginThreadQuery(threadIdRoot);
    notifier.cacheCompleteThreadQuery(threadIdRoot, snapshot, [
      survivor,
    ], queryVersion: queryVersion);
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(
      notifier.cachedThreadReplyIds(threadIdRoot),
      isNot(contains('target')),
    );
    session.setConnected(false);
    await _pumpEventQueue();
    session.setConnected(true);
    await _pumpEventQueue();
    session.emit(_event(id: 'after-reconnect', createdAt: 101));
    await Future<void>.microtask(() {});
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value!
          .any((event) => event.id == 'delete-5'),
      isFalse,
      reason: 'the marker payload was pruned on reconnect',
    );
    expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 2);
    session.emit(deletion(EventKind.nip29DeleteEvent));
    await Future<void>.delayed(const Duration(milliseconds: 300));
    expect(notifier.threadSummaries[threadIdRoot]!.descendantCount, 2);
    expect(notifier.threadSummaries[threadIdRoot]!.isLowerBound, isFalse);
    expect(
      session.queryFilters.where(
        (filter) => filter.extensions.containsKey('depth_limit'),
      ),
      hasLength(1),
    );
  });

  for (final fetched in [false, true]) {
    test(
      'duplicate deletion markers decrement a partial summary only once (fetched: $fetched)',
      () async {
        final session = _RecordingRelaySessionNotifier(
          queryResults: [
            [
              _event(id: threadIdRoot, createdAt: 10),
              _summary(rootId: threadIdRoot, replyCount: 2),
              _bounds(),
            ],
            Exception('recount unavailable'),
          ],
        );
        final container = _buildContainer(session);
        addTearDown(container.dispose);
        container.listen(channelMessagesProvider(_channelId), (_, _) {});
        await _pumpEventQueue();
        final notifier = container.read(
          channelMessagesProvider(_channelId).notifier,
        );
        notifier.cacheConfirmedThreadReplies([
          _event(
            id: 'target',
            createdAt: 20,
            extraTags: const [
              ['e', threadIdRoot, '', 'reply'],
            ],
          ),
        ]);
        for (final kind in [
          EventKind.deletion,
          EventKind.deletion,
          EventKind.nip29DeleteEvent,
        ]) {
          final deletion = NostrEvent(
            id: 'delete-$kind',
            pubkey: 'author',
            createdAt: 100,
            kind: kind,
            tags: const [
              ['h', _channelId],
              ['e', 'target'],
            ],
            content: '',
            sig: '',
          );
          if (fetched) {
            notifier.cacheThreadDeletions([deletion]);
          } else {
            session.emit(deletion);
          }
        }
        await Future<void>.delayed(const Duration(milliseconds: 300));
        expect(notifier.threadSummaries[threadIdRoot]?.descendantCount, 1);
        expect(
          session.queryFilters.where(
            (filter) => filter.extensions.containsKey('depth_limit'),
          ),
          hasLength(1),
        );
      },
    );
  }

  test('a reply newer than the relay recount raises the badge', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [_event(id: threadIdRoot, createdAt: 10), _bounds()],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    relaySession.emit(
      _event(
        id: 'reply-1',
        createdAt: 20,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      ),
    );
    relaySession.emit(
      _summary(rootId: threadIdRoot, replyCount: 1, createdAt: 20),
    );
    // A second reply lands, and its recount is lost or still in flight.
    relaySession.emit(
      _event(
        id: 'reply-2',
        createdAt: 21,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      ),
    );
    await _pumpEventQueue();

    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(notifier.threadSummaries[threadIdRoot]?.replyCount, 1);
    final entries = buildMainTimelineEntries(
      formatTimeline(
        container.read(channelMessagesProvider(_channelId)).value!,
      ),
      relaySummaries: notifier.threadSummaries,
    );
    expect(entries.single.message.id, threadIdRoot);
    expect(entries.single.summary!.replyCount, 2);
    expect(entries.single.summary!.lastReplyAt, 21);
  });

  test(
    'legacy pagination keeps relay cursors independently of ms display order',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        historyResults: [
          [
            _event(
              id: 'a-head',
              createdAt: 20,
              extraTags: [
                ['ms', '100'],
              ],
            ),
            _event(
              id: 'm-head',
              createdAt: 20,
              extraTags: [
                ['ms', '900'],
              ],
            ),
          ],
          [
            _event(
              id: 'z-older',
              createdAt: 20,
              extraTags: [
                ['ms', '500'],
              ],
            ),
          ],
          [],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();

      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      await expectLater(notifier.fetchOlder(), completion(isTrue));
      expect(relaySession.historyFilters.last.until, 20);
      expect(
        relaySession.historyFilters.last.extensions['before_id'],
        'm-head',
      );
      await expectLater(notifier.fetchOlder(), completion(isFalse));
      expect(
        relaySession.historyFilters.last.extensions['before_id'],
        'z-older',
      );

      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['a-head', 'z-older', 'm-head'],
      );
    },
  );

  test(
    'window pagination preserves desktop equal-second channel order',
    () async {
      final relaySession = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: 'a-head', createdAt: 20),
            _bounds(hasMore: true, cursorCreatedAt: 20, cursorId: 'a-head'),
          ],
          [
            _event(id: 'm-older', createdAt: 20),
            _event(id: 'z-older', createdAt: 20),
            _bounds(dTag: '${_channelId.toLowerCase()}:20:a-head'),
          ],
        ],
      );
      final container = _buildContainer(relaySession);
      addTearDown(container.dispose);

      container.read(channelMessagesProvider(_channelId));
      await relaySession.subscribed;
      await _pumpEventQueue();

      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      await expectLater(notifier.fetchOlder(), completion(isTrue));

      expect(
        container
            .read(channelMessagesProvider(_channelId))
            .value
            ?.map((event) => event.id),
        ['z-older', 'm-older', 'a-head'],
      );
    },
  );

  test('concurrent window pagination shares one page request', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: 'head', createdAt: 20),
          _bounds(hasMore: true, cursorCreatedAt: 20, cursorId: 'head'),
        ],
        [
          _event(id: 'older', createdAt: 10),
          _bounds(dTag: '${_channelId.toLowerCase()}:20:head'),
        ],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    final queriesBefore = relaySession.queryFilters.length;
    final results = await Future.wait([
      notifier.fetchOlder(),
      notifier.fetchOlder(),
    ]);

    expect(results, [isTrue, isTrue]);
    expect(relaySession.queryFilters.length - queriesBefore, 1);
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((event) => event.id),
      ['older', 'head'],
    );
  });

  test('window pagination failures return false without exhausting', () async {
    final relaySession = _RecordingRelaySessionNotifier(
      queryResults: [
        [
          _event(id: 'head', createdAt: 20),
          _bounds(hasMore: true, cursorCreatedAt: 20, cursorId: 'head'),
        ],
        Exception('page failed'),
        [
          _event(id: 'older', createdAt: 10),
          _bounds(dTag: '${_channelId.toLowerCase()}:20:head'),
        ],
      ],
    );
    final container = _buildContainer(relaySession);
    addTearDown(container.dispose);

    container.read(channelMessagesProvider(_channelId));
    await relaySession.subscribed;
    await _pumpEventQueue();

    final notifier = container.read(
      channelMessagesProvider(_channelId).notifier,
    );
    expect(notifier.reachedOldest, isFalse);
    await expectLater(notifier.fetchOlder(), completion(isFalse));
    expect(notifier.reachedOldest, isFalse);

    await expectLater(notifier.fetchOlder(), completion(isTrue));
    expect(notifier.reachedOldest, isTrue);
    expect(
      container
          .read(channelMessagesProvider(_channelId))
          .value
          ?.map((e) => e.id),
      ['older', 'head'],
    );
  });

  test(
    'live bursts coalesce into one publish, reconcile intra-batch reply deletion, and notify summaries separately',
    () async {
      final session = _RecordingRelaySessionNotifier(
        queryResults: [
          [
            _event(id: threadIdOtherRoot, createdAt: 11),
            _event(id: threadIdRoot, createdAt: 10),
            _summary(rootId: threadIdOtherRoot, replyCount: 1, createdAt: 15),
            _bounds(),
          ],
          [
            _event(id: 'reconnect-marker', createdAt: 55),
            _event(id: threadIdOtherRoot, createdAt: 11),
            _event(id: threadIdRoot, createdAt: 10),
            _summary(rootId: threadIdOtherRoot, replyCount: 3, createdAt: 50),
            _bounds(),
          ],
        ],
      );
      final container = _buildContainer(session);
      addTearDown(container.dispose);

      var messagePublishes = 0;
      var summaryPublishes = 0;
      final initialLoaded = Completer<void>();
      final reconnectedLoaded = Completer<void>();
      container.listen(channelMessagesProvider(_channelId), (_, next) {
        messagePublishes++;
        final events = next.value;
        if (events != null && !initialLoaded.isCompleted) {
          initialLoaded.complete();
        }
        if (events != null &&
            events.any((e) => e.id == 'reconnect-marker') &&
            !reconnectedLoaded.isCompleted) {
          reconnectedLoaded.complete();
        }
      });
      container.listen(
        channelThreadSummariesProvider((
          channelId: _channelId,
          personal: false,
        )),
        (_, _) {
          summaryPublishes++;
        },
      );
      await session.subscribed;
      await initialLoaded.future;
      messagePublishes = 0;
      summaryPublishes = 0;

      // Step 1: a multi-event burst delivered synchronously publishes once.
      for (var i = 0; i < 10; i++) {
        session.emit(_event(id: 'burst-$i', createdAt: 20 + i));
      }
      await Future<void>.microtask(() {});
      expect(messagePublishes, 1);
      final afterBurst = container
          .read(channelMessagesProvider(_channelId))
          .value!;
      expect(afterBurst.length, 12);

      // Step 2: a reply and its deletion in the same flush reconcile cleanly.
      messagePublishes = 0;
      final reply = _event(
        id: 'ephemeral-reply',
        createdAt: 40,
        extraTags: const [
          ['e', threadIdRoot, '', 'reply'],
        ],
      );
      final deletion = NostrEvent(
        id: 'delete-ephemeral-reply',
        pubkey: 'author',
        createdAt: 41,
        kind: EventKind.deletion,
        tags: const [
          ['h', _channelId],
          ['e', 'ephemeral-reply'],
        ],
        content: '',
        sig: 'sig',
      );
      session.emit(reply);
      session.emit(deletion);
      await Future<void>.microtask(() {});
      expect(messagePublishes, 1);
      final notifier = container.read(
        channelMessagesProvider(_channelId).notifier,
      );
      expect(
        notifier.cachedThreadReplyIds(threadIdRoot),
        isNot(contains('ephemeral-reply')),
      );

      // Step 3: a live 39005 summary updates channelThreadSummariesProvider
      // without republishing channelMessagesProvider.
      final eventsBeforeSummary = container
          .read(channelMessagesProvider(_channelId))
          .value!;
      messagePublishes = 0;
      summaryPublishes = 0;
      session.emit(
        _summary(
          rootId: threadIdOtherRoot,
          replyCount: 3,
          descendantCount: 3,
          createdAt: 50,
        ),
      );
      await Future<void>.microtask(() {});
      expect(messagePublishes, 0);
      expect(summaryPublishes, 1);
      expect(
        identical(
          container.read(channelMessagesProvider(_channelId)).value,
          eventsBeforeSummary,
        ),
        isTrue,
      );
      final summary = container.read(
        channelThreadSummariesProvider((
          channelId: _channelId,
          personal: false,
        )),
      )[threadIdOtherRoot];
      expect(summary?.replyCount, 3);
      expect(summary?.descendantCount, 3);

      // Step 4: after a reconnect rebuild of channelMessagesProvider,
      // channelThreadSummariesProvider keeps receiving live 39005 updates.
      session.setConnected(false);
      session.setConnected(true);
      await reconnectedLoaded.future;
      messagePublishes = 0;
      summaryPublishes = 0;
      session.emit(
        _summary(
          rootId: threadIdOtherRoot,
          replyCount: 4,
          descendantCount: 4,
          createdAt: 60,
        ),
      );
      await Future<void>.microtask(() {});
      expect(messagePublishes, 0);
      expect(summaryPublishes, 1);
      expect(notifier.threadSummaries[threadIdOtherRoot]?.replyCount, 4);
      final afterReconnectSummary = container.read(
        channelThreadSummariesProvider((
          channelId: _channelId,
          personal: false,
        )),
      )[threadIdOtherRoot];
      expect(afterReconnectSummary?.replyCount, 4);
      expect(afterReconnectSummary?.descendantCount, 4);
    },
  );
}

const _channelId = '11111111-1111-4111-8111-111111111111';

class _IdReadTrackingEvent extends NostrEvent {
  final void Function() onIdRead;

  _IdReadTrackingEvent(NostrEvent event, {required this.onIdRead})
    : super(
        id: event.id,
        pubkey: event.pubkey,
        createdAt: event.createdAt,
        kind: event.kind,
        tags: event.tags,
        content: event.content,
        sig: event.sig,
      );

  @override
  String get id {
    onIdRead();
    return super.id;
  }
}

ProviderContainer _buildContainer(_RecordingRelaySessionNotifier relaySession) {
  return ProviderContainer(
    overrides: [relaySessionProvider.overrideWith(() => relaySession)],
  );
}

NostrEvent _event({
  required String id,
  required int createdAt,
  List<List<String>> extraTags = const [],
}) {
  return NostrEvent(
    id: id,
    pubkey: 'alice',
    createdAt: createdAt,
    kind: EventKind.streamMessageV2,
    tags: [
      ['h', _channelId],
      ...extraTags,
    ],
    content: id,
    sig: 'sig',
  );
}

NostrEvent _huddleEvent({
  required String id,
  required int kind,
  required int createdAt,
}) {
  return NostrEvent(
    id: id,
    pubkey: 'alice',
    createdAt: createdAt,
    kind: kind,
    tags: const [
      ['h', _channelId],
    ],
    content: jsonEncode({
      'ephemeral_channel_id': '22222222-2222-4222-8222-222222222222',
    }),
    sig: 'sig',
  );
}

NostrEvent _summary({
  required String rootId,
  required int replyCount,
  int? descendantCount,
  int createdAt = 20,
}) {
  return NostrEvent(
    id: 'summary-$rootId-$createdAt-$replyCount',
    pubkey: 'relay',
    createdAt: createdAt,
    kind: EventKind.channelThreadSummary,
    tags: [
      ['h', _channelId],
      ['e', rootId],
    ],
    content: jsonEncode({
      'reply_count': replyCount,
      'descendant_count': descendantCount ?? replyCount,
      'last_reply_at': 20,
      'participants': ['alice'],
    }),
    sig: 'sig',
  );
}

String _paddedId(String label) => label.padLeft(64, '0');

NostrEvent _joinNotice(String id, int createdAt) => NostrEvent(
  id: id,
  pubkey: 'relay',
  createdAt: createdAt,
  kind: EventKind.systemMessage,
  tags: const [
    ['h', _channelId],
  ],
  content: jsonEncode({
    'type': 'member_joined',
    'actor': 'alice',
    'target': id,
  }),
  sig: 'sig',
);

NostrEvent _bounds({
  bool hasMore = false,
  int? cursorCreatedAt,
  String? cursorId,
  String? dTag,
}) {
  return NostrEvent(
    id: 'bounds-$hasMore-${cursorId ?? dTag ?? 'none'}',
    pubkey: 'relay',
    createdAt: 0,
    kind: EventKind.channelWindowBounds,
    tags: [
      ['d', dTag ?? '${_channelId.toLowerCase()}:head'],
    ],
    content: jsonEncode({
      'has_more': hasMore,
      'next_cursor': hasMore
          ? {'created_at': cursorCreatedAt, 'id': cursorId}
          : null,
    }),
    sig: 'sig',
  );
}

Future<void> _pumpEventQueue() async {
  await Future<void>.delayed(Duration.zero);
  await Future<void>.delayed(Duration.zero);
}

class _DeletedTargetSummaryResponse {
  final NostrEvent summary;
  _DeletedTargetSummaryResponse(this.summary);
}

class _RecordingRelaySessionNotifier extends RelaySessionNotifier {
  Object? historyError;
  final bool failSubscribe;
  final Queue<Object> _queryResults;
  final Queue<List<NostrEvent>> _historyResults;
  final List<String> operations = [];
  final List<NostrFilter> liveFilters = [];
  final List<NostrFilter> historyFilters = [];
  final List<NostrFilter> queryFilters = [];

  /// System notice reads, kept apart from [queryFilters]. They answer
  /// from [noticeResults] in order, or empty once it runs out.
  final List<NostrFilter> noticeFilters = [];
  final Queue<Object> noticeResults = Queue();

  /// Notice reaction and deletion reads ([NostrFilters.channelAux]), kept
  /// apart from [queryFilters].
  /// They answer from [auxEvents] the way the relay does.
  final List<NostrFilter> auxFilters = [];
  final List<NostrEvent> auxEvents = [];
  final List<void Function(NostrEvent)> _listeners = [];
  final Completer<void> _subscribed = Completer<void>();
  final Completer<List<NostrEvent>> _history = Completer<List<NostrEvent>>();
  final Queue<Completer<List<NostrEvent>>> _targetHistories = Queue();

  _RecordingRelaySessionNotifier({
    this.failSubscribe = false,
    List<Object> queryResults = const [],
    List<List<NostrEvent>> historyResults = const [],
  }) : _queryResults = Queue<Object>.of(queryResults),
       _historyResults = Queue<List<NostrEvent>>.of(historyResults);

  Future<void> get subscribed => _subscribed.future;

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  void setConnected(bool connected) {
    state = SessionState(
      status: connected ? SessionStatus.connected : SessionStatus.disconnected,
    );
  }

  @override
  Future<List<NostrEvent>> queryRelay(
    List<NostrFilter> filters, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filters.length == 1 &&
        filters.single.kinds.length == 1 &&
        filters.single.kinds.single == EventKind.systemMessage) {
      noticeFilters.add(filters.single);
      if (noticeResults.isEmpty) return const [];
      final result = noticeResults.removeFirst();
      if (result is Exception) throw result;
      if (result is Future<List<NostrEvent>>) return await result;
      return (result as List<NostrEvent>).toList();
    }
    final targets = filters.length == 1 ? filters.single.tags['#e'] : null;
    if (targets != null &&
        filters.single.limit == NostrFilters.channelAuxLimit &&
        filters.single.kinds.every(
          const {
            EventKind.deletion,
            EventKind.reaction,
            EventKind.nip29DeleteEvent,
          }.contains,
        )) {
      final filter = filters.single;
      auxFilters.add(filter);
      // As for a system channel (NIP-CL): a read sees the channel's events
      // only when it names the channel in `#h`, and sees events with no
      // channel only when it does not.
      final named = filter.tags['#h'];
      final until = filter.until;
      final beforeId = filter.extensions['before_id'] as String?;
      // Newest first, below the cursor, up to the limit, as the relay reads.
      final matched =
          [
            for (final event in auxEvents)
              if (filter.kinds.contains(event.kind) &&
                  (named == null
                      ? event.channelId == null
                      : named.contains(event.channelId)) &&
                  (until == null ||
                      event.createdAt < until ||
                      (event.createdAt == until &&
                          beforeId != null &&
                          event.id.compareTo(beforeId) > 0)) &&
                  event.tags.any(
                    (tag) =>
                        tag.length >= 2 &&
                        tag[0] == 'e' &&
                        targets.contains(tag[1]),
                  ))
                event,
          ]..sort(
            (a, b) => b.createdAt != a.createdAt
                ? b.createdAt.compareTo(a.createdAt)
                : a.id.compareTo(b.id),
          );
      return matched.take(filter.limit).toList();
    }
    operations.add('query');
    queryFilters.addAll(filters);
    if (_queryResults.isEmpty) throw Exception('unsupported');
    final result = _queryResults.removeFirst();
    if (result is Exception) throw result;
    if (result is _DeletedTargetSummaryResponse) {
      // Normal history cannot return soft-deleted reply payloads.
      return filters.single.extensions['resolve_thread_roots'] == true
          ? [result.summary]
          : [];
    }
    if (result is Future<List<NostrEvent>>) return await result;
    return (result as List<NostrEvent>).toList();
  }

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) {
    if (historyError != null) return Future.error(historyError!);
    operations.add('fetch');
    historyFilters.add(filter);
    if (filter.ids != null) {
      final completer = Completer<List<NostrEvent>>();
      _targetHistories.add(completer);
      return completer.future;
    }
    if (_historyResults.isNotEmpty) {
      return Future.value(_historyResults.removeFirst());
    }
    return _history.future;
  }

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async {
    operations.add('subscribe');
    liveFilters.add(filter);
    if (!_subscribed.isCompleted) {
      _subscribed.complete();
    }
    if (failSubscribe) {
      throw Exception('subscribe failed');
    }
    _listeners.add(onEvent);
    if (onClosed != null) _closeListeners.add(onClosed);
    return () {
      _listeners.remove(onEvent);
      if (onClosed != null) _closeListeners.remove(onClosed);
    };
  }

  final _closeListeners = <void Function(String)>[];

  void closeLive(String message) {
    for (final listener in List.of(_closeListeners)) {
      listener(message);
    }
  }

  void emit(NostrEvent event) {
    for (final listener in List.of(_listeners)) {
      listener(event);
    }
  }

  void completeTargetHistory(List<NostrEvent> events) {
    _targetHistories.removeFirst().complete(events);
  }

  void failTargetHistory(Object error) {
    _targetHistories.removeFirst().completeError(error);
  }

  void completeHistory(List<NostrEvent> events) {
    if (!_history.isCompleted) {
      _history.complete(events);
    }
  }

  void failHistory(Object error) {
    if (!_history.isCompleted) {
      _history.completeError(error);
    }
  }
}

class _CursorRelay extends _RecordingRelaySessionNotifier {
  final events = [
    for (var i = 0; i < 350; i++)
      _event(id: i.toString().padLeft(64, '0'), createdAt: 20),
    _event(id: 'older', createdAt: 19),
  ];
  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (filter.ids != null) {
      return events.where((e) => filter.ids!.contains(e.id)).toList();
    }
    final before = filter.extensions['before_id'] as String?;
    return events
        .where(
          (e) =>
              filter.until == null ||
              e.createdAt < filter.until! ||
              (e.createdAt == filter.until &&
                  (before == null || e.id.compareTo(before) > 0)),
        )
        .take(filter.limit)
        .toList();
  }
}
