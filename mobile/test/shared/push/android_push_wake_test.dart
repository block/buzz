import 'dart:async';
import 'dart:io';

import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/push/android_push_wake.dart';
import 'package:buzz/shared/push/push_subscription.dart';
import 'package:buzz/shared/push/push_wake_resolver.dart';
import 'package:buzz/shared/push/push_wake_runner.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/testing.dart';

import '../../helpers/push_wake_fixture.dart';

void main() {
  late Directory directory;
  late PushWakeFixture fixture;

  setUp(() {
    directory = Directory.systemTemp.createTempSync('android-push-wake-');
    fixture = PushWakeFixture(directory);
  });
  tearDown(() => directory.deleteSync(recursive: true));

  group('the wake the native handler receives', () {
    test('carries each notification with where its tap leads', () async {
      final relay = fixture.addCommunity();
      final room = relay.channel();
      final friend = relay.person('Friend');
      final dm = relay.dmChannel();
      final mention = relay.message(room, friend, 'look', mention: relay.me);
      final direct = relay.message(dm, friend, 'hello');
      final handler = fixture.handler();

      final payload = await handler.wake();

      expect(payload['incomplete'], isFalse);
      expect(payload['notifications'], [
        {
          'eventId': direct.id,
          'createdAtMillis': direct.createdAt * 1000,
          'title': 'Friend',
          'body': 'hello',
          'conversationId': '${relay.communityId}:${dm.id}',
          'category': 'directMessage',
          'target': {
            'communityId': relay.communityId,
            'channelId': dm.id,
            'eventId': direct.id,
          },
        },
        {
          'eventId': mention.id,
          'createdAtMillis': mention.createdAt * 1000,
          'title': 'Friend',
          'body': 'look',
          'conversationId': '${relay.communityId}:${room.id}',
          'conversationTitle': '#${room.name}',
          'category': 'mention',
          'target': {
            'communityId': relay.communityId,
            'channelId': room.id,
            'eventId': mention.id,
          },
        },
      ]);
    });

    test('reports a wake that could not read every community', () async {
      final relay = fixture.addCommunity();
      relay.unreachable = true;
      final handler = fixture.handler();

      final payload = await handler.wake();

      expect(payload['notifications'], isEmpty);
      expect(payload['incomplete'], isTrue);
      expect(payload['unreported'], isFalse);

      // A message the wake lost track of is reported too, so the handler
      // shows its generic notification beside any named ones.
      final lost = await PushWakeChannelHandler(
        PushWakeRunner(
          (_) async =>
              const PushWakeResult(notifications: [], unreported: true),
        ),
        loadCommunities: () async => const [],
      ).wake();
      expect(lost['unreported'], isTrue);
    });

    test(
      'gives a wake that arrives mid-run no notifications of its own',
      () async {
        final relay = fixture.addCommunity();
        final dm = relay.dmChannel();
        final friend = relay.person('Friend');
        relay.message(dm, friend, 'hello');
        final hold = Completer<void>();
        relay.hold = hold;
        final handler = fixture.handler();

        final first = handler.wake();
        final second = handler.wake();
        hold.complete();
        final payloads = await Future.wait([first, second]);

        expect((payloads[0]['notifications'] as List), hasLength(1));
        expect(payloads[1], joinedWake);
      },
    );

    test('after a run ends, the next wake gets its own result', () async {
      final relay = fixture.addCommunity();
      final dm = relay.dmChannel();
      final friend = relay.person('Friend');
      final handler = fixture.handler();
      relay.message(dm, friend, 'one');
      expect((await handler.wake())['notifications'] as List, hasLength(1));

      relay.message(dm, friend, 'two', age: const Duration(minutes: 4));
      final next = await handler.wake();

      expect(
        [for (final n in next['notifications'] as List) (n as Map)['body']],
        ['two'],
      );
    });

    test('a run looks up no longer than the handler has left', () async {
      fixture.addCommunity();
      final budgets = <Duration>[];
      final handler = PushWakeChannelHandler(
        PushWakeRunner((budget) {
          budgets.add(budget);
          return fixture.wake(timeouts: PushWakeTimeouts(total: budget));
        }),
        loadCommunities: () async => [
          for (final r in fixture.relays) r.community,
        ],
      );
      // A slow engine start leaves less than the runner's own budget; a sent
      // time past it, a missing one, or one already spent fall back to the
      // budget, or to nothing.
      for (final (arguments, expected) in [
        ({'remainingMillis': 1200}, const Duration(milliseconds: 1200)),
        ({'remainingMillis': 60000}, const Duration(seconds: 5)),
        (null, const Duration(seconds: 5)),
        ({'remainingMillis': -5}, Duration.zero),
      ]) {
        budgets.clear();
        await handler.wake(remaining: wakeRemaining(arguments));
        // The pass gets what is left of the run's budget, a hair under it.
        expect(
          (expected - budgets.single).inMilliseconds,
          inInclusiveRange(0, 100),
          reason: '$arguments',
        );
      }
    });
  });

  group('before the notifications are posted', () {
    late FakePushRelay relay;

    setUp(() {
      relay = fixture.addCommunity();
      relay.message(relay.dmChannel(), relay.person('Friend'), 'hello');
    });

    Future<List<Object?>> notifications(
      Future<List<Community>> Function() loadNow,
    ) async =>
        (await fixture.handler(loadNow: loadNow).wake())['notifications']
            as List<Object?>;

    test('a community that is unchanged still posts', () async {
      expect(await notifications(() async => [relay.community]), hasLength(1));
    });

    test('a community removed during the run posts nothing', () async {
      expect(await notifications(() async => const []), isEmpty);
    });

    test('a community whose push was turned off posts nothing', () async {
      final off = relay.community.copyWith(pushNotificationsEnabled: false);
      expect(await notifications(() async => [off]), isEmpty);
    });

    test('a community whose subscription was cleared posts nothing', () async {
      final cleared = relay.community.copyWith(
        pushSubscriptionState: const BuzzPushLeaseSubscriptionState.desired(),
      );
      expect(await notifications(() async => [cleared]), isEmpty);
    });

    test('a community now signed in as someone else posts nothing', () async {
      final other = FakePerson('Other');
      final replaced = relay.community.copyWith(
        pubkey: other.pubkey,
        nsec: other.keys.nsec,
      );
      expect(await notifications(() async => [replaced]), isEmpty);
    });

    test('a community that moved to another relay posts nothing', () async {
      final moved = relay.community.copyWith(
        relayUrl: 'https://elsewhere.example.org',
      );
      expect(await notifications(() async => [moved]), isEmpty);
    });

    test('only the community that changed loses its notifications', () async {
      final kept = fixture.addCommunity();
      kept.message(kept.dmChannel(), kept.person('Other'), 'hi');
      final payload = await fixture
          .handler(loadNow: () async => [kept.community])
          .wake();

      expect(
        [for (final n in payload['notifications'] as List) (n as Map)['body']],
        ['hi'],
      );
    });

    test('a community removed while the relay answers posts nothing', () async {
      final hold = Completer<void>();
      relay.hold = hold;
      var removed = false;
      final handler = fixture.handler(
        loadNow: () async => removed ? const [] : [relay.community],
      );

      final payload = handler.wake();
      // The sign-out lands while the relay is still thinking.
      while (relay.queries.isEmpty) {
        await Future<void>.delayed(Duration.zero);
      }
      removed = true;
      hold.complete();

      expect((await payload)['notifications'], isEmpty);
    });

    test('communities that cannot be read post no preview, and the generic '
        'notification stays', () async {
      final unread = await fixture
          .handler(
            loadNow: () => Completer<List<Community>>().future,
            grace: const Duration(milliseconds: 20),
          )
          .wake();
      expect(unread['notifications'], isEmpty);
      expect(unread['unreported'], isTrue);

      // The first wake recorded its message as shown, so this one has a new
      // message to post.
      relay.message(
        relay.dmChannel(),
        relay.person('Friend'),
        'again',
        age: const Duration(minutes: 1),
      );
      final broken = await fixture
          .handler(loadNow: () async => throw StateError('storage'))
          .wake();
      expect(broken['notifications'], isEmpty);
      expect(broken['unreported'], isTrue);
    });

    test('a failed community removed during the run is not reported', () async {
      final gone = fixture.addCommunity()..unreachable = true;
      final payload = await fixture
          .handler(loadNow: () async => [relay.community])
          .wake();

      expect(payload['notifications'], hasLength(1));
      expect(payload['incomplete'], isFalse);

      // While it is still there, its failure is reported.
      relay.message(
        relay.dmChannel(),
        relay.person('Friend'),
        'again',
        age: const Duration(minutes: 1),
      );
      final kept = await fixture
          .handler(loadNow: () async => [relay.community, gone.community])
          .wake();
      expect(kept['notifications'], hasLength(1));
      expect(kept['incomplete'], isTrue);
    });

    test(
      'a wake with nothing to post or report reads no communities again',
      () async {
        relay.events.clear();
        var reads = 0;
        final payload = await fixture
            .handler(
              loadNow: () async {
                reads++;
                return [relay.community];
              },
            )
            .wake();

        expect(payload['incomplete'], isFalse);
        expect(reads, 0);
      },
    );

    test('a failed community signed out during the run raises no generic '
        'notification', () async {
      relay.unreachable = true;
      final payload = await fixture
          .handler(loadNow: () async => const [])
          .wake();

      expect(payload['notifications'], isEmpty);
      expect(payload['incomplete'], isFalse);
      expect(payload['unreported'], isFalse);
    });

    test('a failed community still there keeps the wake incomplete', () async {
      relay.unreachable = true;
      final payload = await fixture.handler().wake();

      expect(payload['incomplete'], isTrue);
    });

    test('a failed wake whose recheck fails is returned unchanged', () async {
      relay.unreachable = true;
      final payload = await fixture
          .handler(loadNow: () async => throw StateError('storage'))
          .wake();

      expect(payload['notifications'], isEmpty);
      expect(payload['incomplete'], isTrue);
      expect(payload['unreported'], isFalse);
    });
  });

  test('a wake sends the relay the headers the community needs', () async {
    final relay = fixture.addCommunity();
    final dm = relay.dmChannel();
    relay.message(dm, relay.person('Friend'), 'hello');
    final seen = <String?>[];
    final client = MockClient((request) async {
      seen.add(request.headers['Nostr-Federated-Identity']);
      return relay.handle(request);
    });
    final asked = <String>[];

    final result = await resolvePushWake(
      store: fixture.openStore(),
      loadCommunities: () async => [relay.community],
      httpClient: client,
      relayHeaders: (community) async {
        asked.add(community.id);
        return {'Nostr-Federated-Identity': 'Bearer assertion'};
      },
      now: () => pushWakeClock,
    );

    expect(result.notifications, hasLength(1));
    // Once for the wake, whichever queries follow.
    expect(asked, [relay.communityId]);
    expect(seen, isNotEmpty);
    expect(seen.toSet(), {'Bearer assertion'});
  });

  test(
    'a community whose headers cannot be read is reported incomplete',
    () async {
      final refused = fixture.addCommunity();
      refused.message(refused.dmChannel(), refused.person('Friend'), 'hello');
      final reachable = fixture.addCommunity();
      final other = reachable.dmChannel();
      reachable.message(other, reachable.person('Other'), 'hi');

      final result = await resolvePushWake(
        store: fixture.openStore(),
        loadCommunities: () async => [refused.community, reachable.community],
        httpClient: fixture.client,
        relayHeaders: (community) async => community.id == refused.communityId
            ? throw StateError('no session')
            : const {},
        now: () => pushWakeClock,
      );

      expect(result.failedCommunityIds, [refused.communityId]);
      expect([for (final n in result.notifications) n.body], ['hi']);
    },
  );
}
