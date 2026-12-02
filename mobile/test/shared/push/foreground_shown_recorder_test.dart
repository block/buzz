import 'dart:io';

import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/community/community_provider.dart';
import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/push/foreground_shown_recorder.dart';
import 'package:buzz/shared/push/shown_message_store.dart';
import 'package:buzz/shared/relay/app_lifecycle_provider.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/relay/relay_provider.dart';
import 'package:buzz/shared/relay/relay_session.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;

import '../../helpers/push_wake_fixture.dart';
import '../../helpers/recording_diagnostics.dart';

void main() {
  late Directory directory;
  late PushWakeFixture fixture;
  late FakePushRelay relay;
  late FakeChannel dm;
  late FakeChannel room;
  late FakePerson friend;

  setUp(() {
    directory = Directory.systemTemp.createTempSync('foreground-shown-');
    fixture = PushWakeFixture(directory);
    relay = fixture.addCommunity();
    dm = relay.dmChannel();
    room = relay.channel();
    friend = relay.person('Friend');
  });
  tearDown(() => directory.deleteSync(recursive: true));

  ForegroundShownRecorder recorder({
    Future<ShownMessageStore> Function()? openStore,
    DiagnosticReporter reporter = const NoopDiagnosticReporter(),
    bool Function()? isForeground,
  }) => ForegroundShownRecorder(
    communityId: relay.communityId,
    myPubkey: relay.me.pubkey,
    subscriptions: relay.community.pushSubscriptionState.authoritative,
    isForeground: isForeground ?? () => true,
    openStore: openStore ?? () async => fixture.openStore(),
    reporter: reporter,
  );

  Future<bool> claimedByApp(NostrEvent event) async {
    // Claiming again wins only when the app had not recorded it.
    return !await fixture.openStore().claim(
      relay.communityId,
      event.id,
      DateTime.fromMillisecondsSinceEpoch(event.createdAt * 1000, isUtc: true),
    );
  }

  test('records a DM and a mention, and nothing a wake would skip', () async {
    final muted = relay.dmChannel();
    relay.mute(muted);
    final bystander = relay.person('Bystander');

    final direct = relay.message(dm, friend, 'hello');
    final mention = relay.message(room, friend, 'look', mention: relay.me);
    // A wake claims a message with no text too, then skips it.
    final textless = relay.message(dm, friend, '`` ``');
    final skipped = [
      relay.message(dm, relay.me, 'from my laptop'),
      relay.message(muted, friend, 'muted'),
      relay.message(
        room,
        friend,
        'everyone!',
        mention: relay.me,
        extraMentions: List.generate(20, (_) => nostr.Keys.generate().public),
      ),
      relay.message(room, bystander, 'unrelated'),
      // A mention with no channel.
      NostrEvent.fromJson({
        ...direct.toJson(),
        'id': '${'0' * 63}1',
        'tags': const [],
      }),
    ];

    final recording = recorder();
    for (final event in [direct, mention, textless, ...skipped]) {
      recording.observe(event);
    }
    await recording.idle;

    expect(await claimedByApp(direct), isTrue);
    expect(await claimedByApp(mention), isTrue);
    expect(await claimedByApp(textless), isTrue);
    for (final event in skipped) {
      expect(await claimedByApp(event), isFalse, reason: event.content);
    }
  });

  test('claims an event once however often it is delivered', () async {
    final claims = <String>[];
    final recording = recorder(openStore: () async => _RecordingStore(claims));
    final event = relay.message(dm, friend, 'hello');

    recording
      ..observe(event)
      ..observe(event);
    await recording.idle;
    recording.observe(event);
    await recording.idle;

    expect(claims, [event.id]);
  });

  test('records nothing once the app leaves the foreground, while the '
      'connection lingers', () async {
    final binding = TestWidgetsFlutterBinding.ensureInitialized();
    final session = RelaySessionNotifier();
    final container = ProviderContainer(
      overrides: [relaySessionProvider.overrideWith(() => session)],
    );
    addTearDown(() {
      // Disposed first, so coming back doesn't reconnect.
      container.dispose();
      for (final state in [
        AppLifecycleState.hidden,
        AppLifecycleState.inactive,
        AppLifecycleState.resumed,
      ]) {
        binding.handleAppLifecycleStateChanged(state);
      }
    });
    // The app root watches it from the first frame.
    container.read(appForegroundProvider);
    final claims = <String>[];
    final recording = recorder(
      openStore: () async => _RecordingStore(claims),
      isForeground: () => container.read(appForegroundProvider),
    );
    final remove = session.addLiveEventObserver(recording.observe);
    addTearDown(remove);
    final subscribe = session.subscribe(
      NostrFilter(
        kinds: EventKind.channelEventKinds,
        tags: {
          '#h': [dm.id],
        },
        limit: 0,
      ),
      (_) {},
    );
    session.debugHandleMessage(['EOSE', 'l-1']);
    final unsubscribe = await subscribe;
    addTearDown(unsubscribe);
    Future<void> deliver(NostrEvent event) async {
      session.debugHandleMessage(['EVENT', 'l-1', event.toJson()]);
      session.debugFlushEventBuffer();
      await recording.idle;
    }

    final seen = relay.message(dm, friend, 'on screen');
    await deliver(seen);
    // Leaving the app pauses the session, whose socket stays open for a grace
    // period.
    for (final state in [
      AppLifecycleState.inactive,
      AppLifecycleState.hidden,
      AppLifecycleState.paused,
    ]) {
      binding.handleAppLifecycleStateChanged(state);
    }
    final hidden = relay.message(dm, friend, 'after leaving');
    await deliver(hidden);
    expect(claims, [seen.id]);
  });

  test('keeps a bounded record when no wake ever runs', () async {
    const kept = DirectoryShownMessageStore.maxRecorded;
    final direct = relay.message(dm, friend, 'hello');
    final recording = recorder();
    for (var n = 0; n < kept + 600; n++) {
      recording.observe(
        NostrEvent.fromJson({
          ...direct.toJson(),
          'id': n.toRadixString(16).padLeft(64, '0'),
          'created_at': direct.createdAt - kept - 600 + n,
        }),
      );
    }
    await recording.idle;
    final claims = [
      for (final entry in directory.listSync(recursive: true))
        if (entry is File && entry.uri.pathSegments.last.startsWith('c-'))
          entry,
    ];
    expect(
      claims.length,
      lessThanOrEqualTo(kept + DirectoryShownMessageStore.maxPrunedPerWake),
    );
  });

  test('a store that fails is reported once, and every message is tried '
      'again', () async {
    final reporter = RecordingDiagnostics();
    final claims = <String>[];
    var opens = 0;
    final store = _RecordingStore(claims, fail: 1);
    final recording = recorder(
      reporter: reporter,
      openStore: () async {
        if (opens++ == 0) throw StateError('no storage');
        return store;
      },
    );
    final first = relay.message(dm, friend, 'one');
    final second = relay.message(dm, friend, 'two');

    recording.observe(first);
    await recording.idle;
    recording.observe(first);
    await recording.idle;
    // The open failed, then the record: the first is still not recorded.
    expect(claims, isEmpty);
    recording
      ..observe(first)
      ..observe(second);
    await recording.idle;

    expect(reporter.errors, [(StateError, DiagnosticOperation.storedData)]);
    expect(claims, [first.id, second.id]);
    expect(opens, 2);
  });

  test('ignores a live event whose id is not an event id', () async {
    final reporter = RecordingDiagnostics();
    final recording = recorder(reporter: reporter);
    final direct = relay.message(dm, friend, 'hello');

    recording.observe(
      NostrEvent.fromJson({...direct.toJson(), 'id': 'not-an-event-id'}),
    );
    await recording.idle;

    expect(reporter.errors, isEmpty);
  });

  group('the provider', () {
    tearDown(() => debugDefaultTargetPlatformOverride = null);

    /// Keeps the provider alive with [active] as the active community, and
    /// returns the claims its store records as `community id`.
    Future<
      ({
        List<String> claims,
        Future<void> Function(Community) switchTo,
        Future<void> Function(NostrEvent) deliver,
      })
    >
    install(Community active) async {
      // The app's foreground state follows the binding's lifecycle.
      TestWidgetsFlutterBinding.ensureInitialized();
      final claims = <String>[];
      final session = RelaySessionNotifier();
      final container = ProviderContainer(
        overrides: [
          relaySessionProvider.overrideWith(() => session),
          activeCommunityProvider.overrideWith((ref) async => active),
          myPubkeyProvider.overrideWith((ref) {
            ref.watch(activeCommunityProvider);
            return active.pubkey;
          }),
          shownMessageStoreOpenerProvider.overrideWithValue(
            () async => _CommunityStore(claims),
          ),
        ],
      );
      addTearDown(container.dispose);
      final subscription = container.listen(
        foregroundShownRecorderProvider,
        (_, _) {},
      );
      addTearDown(subscription.close);
      var subscriptions = 0;
      Future<void> switchTo(Community community) async {
        active = community;
        container.invalidate(activeCommunityProvider);
        await container.read(activeCommunityProvider.future);
        await pumpEventQueue();
        // A switch restarts the session, which drops its subscriptions.
        final subscribe = session.subscribe(
          NostrFilter(kinds: EventKind.channelEventKinds, limit: 0),
          (_) {},
        );
        session.debugHandleMessage(['EOSE', 'l-${++subscriptions}']);
        addTearDown(await subscribe);
      }

      await switchTo(active);
      return (
        claims: claims,
        switchTo: switchTo,
        deliver: (NostrEvent event) async {
          session.debugHandleMessage([
            'EVENT',
            'l-$subscriptions',
            event.toJson(),
          ]);
          session.debugFlushEventBuffer();
          await pumpEventQueue();
        },
      );
    }

    test('records on Android while push is on, and moves with the active '
        'community', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      final other = fixture.addCommunity();
      final otherDm = other.dmChannel();
      final otherFriend = other.person('Other friend');
      final app = await install(relay.community);

      final first = relay.message(dm, friend, 'one');
      await app.deliver(first);
      await app.switchTo(other.community);
      final second = other.message(otherDm, otherFriend, 'two');
      await app.deliver(second);
      await app.switchTo(
        other.community.copyWith(pushNotificationsEnabled: false),
      );
      await app.deliver(other.message(otherDm, otherFriend, 'push off'));

      expect(app.claims, [
        '${relay.communityId} ${first.id}',
        '${other.communityId} ${second.id}',
      ]);
    });

    test('records nothing on iOS', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      final app = await install(relay.community);

      await app.deliver(relay.message(dm, friend, 'hello'));

      expect(app.claims, isEmpty);
    });
  });

  test(
    'records an event the session delivers to a live subscription',
    () async {
      final session = RelaySessionNotifier();
      final recording = recorder();
      final remove = session.addLiveEventObserver(recording.observe);
      addTearDown(remove);
      final subscribe = session.subscribe(
        NostrFilter(
          kinds: EventKind.channelEventKinds,
          tags: {
            '#h': [dm.id],
          },
          limit: 0,
        ),
        (_) {},
      );
      session.debugHandleMessage(['EOSE', 'l-1']);
      final unsubscribe = await subscribe;
      addTearDown(unsubscribe);

      final event = relay.message(dm, friend, 'hello');
      session.debugHandleMessage(['EVENT', 'l-1', event.toJson()]);
      session.debugFlushEventBuffer();
      await recording.idle;

      expect(await claimedByApp(event), isTrue);
    },
  );
}

class _RecordingStore implements ShownMessageStore {
  _RecordingStore(this.claims, {this.fail = 0});

  final List<String> claims;

  /// How many records fail before they succeed.
  int fail;

  @override
  Future<ShownRecordNewest?> newestShown(String community) async => null;

  @override
  Future<void> recordBaseline(
    String community,
    DateTime at, {
    bool restart = false,
  }) => throw UnimplementedError('the app records no baseline here');

  @override
  Future<bool> claim(String community, String eventId, DateTime createdAt) =>
      throw UnimplementedError('the app never claims');

  @override
  Future<void> recordShown(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    if (fail-- > 0) throw StateError('storage full');
    claims.add(eventId);
  }
}

class _CommunityStore implements ShownMessageStore {
  _CommunityStore(this.claims);

  /// Each record, as `community id`.
  final List<String> claims;

  @override
  Future<ShownRecordNewest?> newestShown(String community) async => null;

  @override
  Future<void> recordBaseline(
    String community,
    DateTime at, {
    bool restart = false,
  }) => throw UnimplementedError('the app records no baseline here');

  @override
  Future<bool> claim(String community, String eventId, DateTime createdAt) =>
      throw UnimplementedError('the app never claims');

  @override
  Future<void> recordShown(
    String community,
    String eventId,
    DateTime createdAt,
  ) async => claims.add('$community $eventId');
}
