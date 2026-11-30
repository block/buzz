import 'dart:async';
import 'dart:io';

import 'package:buzz/shared/diagnostics/diagnostic_reporter.dart';
import 'package:buzz/shared/push/foreground_shown_recorder.dart';
import 'package:buzz/shared/push/shown_message_store.dart';
import 'package:buzz/shared/relay/nostr_models.dart';
import 'package:buzz/shared/relay/relay_session.dart';
import 'package:flutter_test/flutter_test.dart';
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
  }) => ForegroundShownRecorder(
    communityId: relay.communityId,
    myPubkey: relay.me.pubkey,
    subscriptions: relay.community.pushSubscriptionState.authoritative,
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
      relay.message(dm, friend, '`` ``'),
      // A mention with no channel.
      NostrEvent.fromJson({
        ...direct.toJson(),
        'id': '${'0' * 63}1',
        'tags': const [],
      }),
    ];

    final recording = recorder();
    for (final event in [direct, mention, ...skipped]) {
      recording.observe(event);
    }
    await recording.idle;

    expect(await claimedByApp(direct), isTrue);
    expect(await claimedByApp(mention), isTrue);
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

  test('claims in the order events arrive, one at a time', () async {
    final claims = <String>[];
    final gate = Completer<void>();
    final recording = recorder(
      openStore: () async => _RecordingStore(claims, gate: gate.future),
    );
    final first = relay.message(dm, friend, 'one');
    final second = relay.message(dm, friend, 'two');

    recording
      ..observe(first)
      ..observe(second);
    await pumpEventQueue();
    expect(claims, isEmpty);
    gate.complete();
    await recording.idle;

    expect(claims, [first.id, second.id]);
  });

  test(
    'a store that fails is reported, and later events still record',
    () async {
      final reporter = RecordingDiagnostics();
      final claims = <String>[];
      final recording = recorder(
        reporter: reporter,
        openStore: () async => _RecordingStore(claims, failFirst: true),
      );
      final first = relay.message(dm, friend, 'one');
      final second = relay.message(dm, friend, 'two');

      recording
        ..observe(first)
        ..observe(second);
      await recording.idle;

      expect(reporter.errors, [(StateError, DiagnosticOperation.storedData)]);
      expect(claims, [second.id]);
    },
  );

  test('a store that cannot be opened is reported', () async {
    final reporter = RecordingDiagnostics();
    final recording = recorder(
      reporter: reporter,
      openStore: () async => throw StateError('no storage'),
    );

    recording.observe(relay.message(dm, friend, 'one'));
    await recording.idle;

    expect(reporter.errors, [(StateError, DiagnosticOperation.storedData)]);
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
  _RecordingStore(this.claims, {this.gate, this.failFirst = false});

  final List<String> claims;
  final Future<void>? gate;
  bool failFirst;

  @override
  Future<DateTime?> newestShown(String community) async => null;

  @override
  Future<bool> claim(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    await gate;
    if (failFirst) {
      failFirst = false;
      throw StateError('storage full');
    }
    claims.add(eventId);
    return true;
  }
}
