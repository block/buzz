import 'dart:async';

import 'package:buzz/features/age_gate/age_signal_provider.dart';
import 'package:buzz/shared/huddle/huddle.dart';
import 'package:clock/clock.dart';
import 'package:fake_async/fake_async.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

const _parameters = HuddleConnectionParameters(
  relayWebSocketUrl: 'wss://relay.example',
  nsec: 'test-signing-key',
  parentChannelId: 'channel',
  ephemeralChannelId: 'huddle',
);

void main() {
  test(
    'reconciles a late side admission without opening a muted mic',
    () async {
      final harness = _Harness();
      final controller = harness.controller;
      await controller.join(
        _parameters,
        currentPubkey: 'owner',
        isCreator: true,
      );
      await Future<void>.delayed(Duration.zero);
      expect(harness.state.phase, HuddleSessionPhase.connected);
      expect(harness.state.participantPubkeys, ['owner', 'someone']);
      expect(harness.main.muteChanges, [false]);

      await controller.setMuted(true);
      harness.admissions.side = _grant('side');
      harness.main.emit(HuddleRoomChange.hint);
      await harness.side.applied.future;
      expect(harness.side.muteChanges, [true]);

      await controller.setMuted(false);
      expect(harness.main.muteChanges, [false, true, false]);
      expect(harness.side.muteChanges, [true, false]);

      harness.main.emit(HuddleRoomChange.reconnecting);
      expect(harness.state.phase, HuddleSessionPhase.reconnecting);
      harness.main.emit(HuddleRoomChange.reconnected);
      expect(harness.state.phase, HuddleSessionPhase.connected);
      await Future<void>.delayed(Duration.zero);

      harness.admissions.side = null;
      harness.main.emit(HuddleRoomChange.hint);
      await harness.side.closed.future;
      expect(harness.main.closed.isCompleted, isFalse);
      expect(harness.audio.running, isTrue);

      await controller.leave();
      expect(harness.main.closed.isCompleted, isTrue);
      expect(harness.audio.running, isFalse);
      expect(harness.admissions.departures, ['main']);
      expect(harness.state.phase, HuddleSessionPhase.idle);
    },
  );

  test('renews the main lease and observes the side lease independently', () {
    fakeAsync((time) {
      final harness = _Harness();
      final start = clock.now();
      harness.admissions.mainDeadline = start.add(const Duration(seconds: 120));
      harness.admissions.side = _grant(
        'side',
        deadline: start.add(const Duration(seconds: 100)),
      );

      unawaited(harness.controller.join(_parameters));
      time.flushMicrotasks();
      expect(harness.side.connects, 1);

      final renewal = Completer<DateTime>();
      harness.admissions.renewResponse = renewal.future;
      time.elapse(const Duration(seconds: 59));
      expect(harness.admissions.renewals, 0);
      time.elapse(const Duration(seconds: 1));
      expect(harness.admissions.renewals, 1);
      renewal.completeError(
        const HuddleAdmissionException(
          'temporarily unavailable',
          retryAfter: Duration(seconds: 3),
        ),
      );
      time.flushMicrotasks();

      final retry = Completer<DateTime>();
      harness.admissions.renewResponse = retry.future;
      time.elapse(const Duration(seconds: 3));
      expect(harness.admissions.renewals, 2);
      retry.complete(start.add(const Duration(seconds: 183)));
      time.flushMicrotasks();

      harness.side.admissionDeadline = start.add(const Duration(seconds: 150));
      harness.side.emit(HuddleRoomChange.deadline);
      time.elapse(const Duration(seconds: 58));
      expect(harness.main.closed.isCompleted, isFalse);
      expect(harness.side.closed.isCompleted, isFalse);

      final late = Completer<DateTime>();
      harness.admissions.renewResponse = late.future;
      time.elapse(const Duration(seconds: 2));
      expect(harness.admissions.renewals, 3);
      harness.admissions.side = null;
      time.elapse(const Duration(seconds: 27));
      expect(harness.side.closed.isCompleted, isTrue);
      expect(harness.main.closed.isCompleted, isFalse);
      unawaited(harness.controller.leave());
      time.flushMicrotasks();
      expect(harness.state.phase, HuddleSessionPhase.idle);
      expect(harness.audio.running, isFalse);
      expect(harness.side.closed.isCompleted, isTrue);
      expect(harness.admissions.departures, isEmpty);
      late.complete(start.add(const Duration(seconds: 243)));
      time.elapse(const Duration(minutes: 3));
      expect(harness.admissions.departures, ['main']);
      expect(harness.admissions.renewals, 3);
    });
  });

  test('closes local media when renewal never succeeds before expiry', () {
    fakeAsync((time) {
      final harness = _Harness();
      harness.admissions.mainDeadline = clock.now().add(
        const Duration(seconds: 120),
      );
      final pending = Completer<DateTime>();
      harness.admissions.renewResponse = pending.future;
      unawaited(harness.controller.join(_parameters));
      time.flushMicrotasks();

      time.elapse(const Duration(seconds: 119));
      expect(harness.audio.running, isTrue);
      expect(harness.admissions.renewals, 1);
      time.elapse(const Duration(seconds: 1));
      expect(harness.audio.running, isFalse);
      expect(harness.state.phase, HuddleSessionPhase.failed);

      pending.complete(clock.now().add(const Duration(minutes: 2)));
      time.elapse(const Duration(minutes: 2));
      expect(harness.admissions.renewals, 1);
      expect(harness.state.phase, HuddleSessionPhase.failed);
    });
  });

  test('retiring a call discards a pending side-room response', () async {
    final harness = _Harness();
    final completion = Completer<List<HuddleGrant>>();
    harness.admissions.sideResponse = completion.future;
    await harness.controller.join(_parameters);
    await harness.admissions.sideRequested.future;

    await harness.controller.leave();
    completion.complete([_grant('side')]);
    await Future<void>.delayed(Duration.zero);
    expect(harness.side.connects, 0);
    expect(harness.state.phase, HuddleSessionPhase.idle);
  });

  test('mute reaches a live side room while main reconnects', () async {
    final harness = _Harness();
    harness.admissions.side = _grant('side');
    await harness.controller.join(_parameters);
    await harness.side.applied.future;
    expect(harness.side.muteChanges, [false]);

    harness.main.emit(HuddleRoomChange.reconnecting);
    expect(harness.state.phase, HuddleSessionPhase.reconnecting);
    await harness.controller.setMuted(true);
    expect(harness.state.isMuted, isTrue);
    expect(harness.side.muteChanges, [false, true]);
    expect(harness.main.muteChanges, [false], reason: 'main is resuming');

    harness.main.emit(HuddleRoomChange.reconnected);
    await Future<void>.delayed(Duration.zero);
    expect(harness.state.phase, HuddleSessionPhase.connected);
    expect(harness.main.muteChanges, [false, true]);
    expect(harness.side.closed.isCompleted, isFalse);
  });

  test('one failed side lookup recovers without another hint', () {
    fakeAsync((time) {
      final harness = _Harness();
      harness.admissions.sideFailures = 1;
      harness.admissions.side = _grant('side');
      unawaited(harness.controller.join(_parameters));
      time.flushMicrotasks();
      expect(harness.state.issue, 'Agent audio is unavailable.');
      expect(harness.side.connects, 0);

      // Hints during the Retry-After window coalesce into its one retry.
      time.elapse(const Duration(seconds: 1));
      harness.main.emit(HuddleRoomChange.hint);
      harness.main.emit(HuddleRoomChange.hint);
      time.elapse(const Duration(milliseconds: 1999));
      expect(harness.admissions.sideLookups, 1);
      time.elapse(const Duration(milliseconds: 1));
      expect(harness.admissions.sideLookups, 2);
      time.elapse(const Duration(seconds: 30));
      expect(harness.admissions.sideLookups, 2);
      expect(harness.side.connects, 1);
      expect(harness.state.issue, isNull);
      expect(harness.state.phase, HuddleSessionPhase.connected);
      expect(harness.main.connects, 1);

      // A terminal side close rediscovers on its own.
      harness.side.emit(HuddleRoomChange.closed);
      time.flushMicrotasks();
      expect(harness.state.issue, 'Agent audio is unavailable.');
      expect(harness.side.closed.isCompleted, isTrue);
      time.elapse(const Duration(seconds: 1));
      expect(harness.admissions.sideLookups, 3);
      expect(harness.laterSides.single.connects, 1);
      expect(harness.state.issue, isNull);
      unawaited(harness.controller.leave());
      time.flushMicrotasks();
    });
  });

  test(
    'confirmed age restriction tears down media and refuses a join',
    () async {
      final harness = _Harness();
      await harness.controller.join(_parameters);
      expect(harness.audio.running, isTrue);
      harness.age.restrict();
      await harness.main.closed.future;
      await harness.audio.stopped.future;
      expect(harness.state.phase, HuddleSessionPhase.idle);
      await expectLater(harness.controller.join(_parameters), throwsStateError);
      expect(harness.main.connects, 1);
    },
  );
}

HuddleGrant _grant(String room, {DateTime? deadline}) => HuddleGrant(
  url: 'wss://livekit.example',
  token: 'test-grant',
  room: room,
  admission: room,
  identity: 'owner:$room',
  deadline: deadline ?? clock.now().add(const Duration(hours: 1)),
);

final class _Harness {
  final age = _Age();
  final admissions = _Admissions();
  final audio = _Audio();
  final main = _Room();
  final side = _Room();
  final laterSides = <_Room>[];
  var _sideRooms = 0;
  late final container = ProviderContainer(
    overrides: [
      ageSignalProvider.overrideWith(() => age),
      huddleAdmissionProvider.overrideWithValue(admissions),
      huddlePlatformAudioProvider.overrideWithValue(() => audio),
      huddleRoomFactoryProvider.overrideWithValue(
        (publishOnly) => !publishOnly
            ? main
            : _sideRooms++ == 0
            ? side
            : (laterSides..add(_Room())).last,
      ),
    ],
  );

  _Harness() {
    final subscription = container.listen(huddleSessionProvider, (_, _) {});
    addTearDown(container.dispose);
    addTearDown(subscription.close);
  }

  HuddleSessionNotifier get controller =>
      container.read(huddleSessionProvider.notifier);
  HuddleSessionState get state => container.read(huddleSessionProvider);
}

final class _Age extends AgeSignalNotifier {
  @override
  AgeSignalState build() => AgeSignalState.allowed;

  void restrict() => state = AgeSignalState.restricted;
}

final class _Admissions implements HuddleAdmissionClient {
  HuddleGrant? side;
  Future<List<HuddleGrant>>? sideResponse;
  int sideFailures = 0;
  int sideLookups = 0;
  DateTime? mainDeadline;
  Future<DateTime>? renewResponse;
  int renewals = 0;
  final sideRequested = Completer<void>();
  final departures = <String>[];

  @override
  Future<HuddleGrant> join(HuddleConnectionParameters parameters) async =>
      _grant('main', deadline: mainDeadline);

  @override
  Future<DateTime> renew(
    HuddleConnectionParameters parameters,
    HuddleGrant main,
  ) async {
    renewals++;
    return renewResponse ?? main.deadline;
  }

  @override
  Future<List<HuddleGrant>> sideRooms(
    HuddleConnectionParameters parameters,
    HuddleGrant main,
  ) async {
    if (!sideRequested.isCompleted) sideRequested.complete();
    sideLookups++;
    if (sideFailures > 0) {
      sideFailures--;
      throw const HuddleAdmissionException(
        'Unable to get a Huddle admission.',
        retryAfter: Duration(seconds: 3),
      );
    }
    if (sideResponse case final response?) return response;
    return [?side];
  }

  @override
  Future<void> leave(
    HuddleConnectionParameters parameters,
    HuddleGrant grant,
  ) async => departures.add(grant.admission);
}

final class _Audio implements HuddlePlatformAudio {
  bool running = false;
  final stopped = Completer<void>();

  @override
  Future<bool> requestMicrophone() async => true;

  @override
  Future<bool> openSettings() async => true;

  @override
  Future<void> start() async => running = true;

  @override
  Future<void> setSpeaker(bool enabled) async {}

  @override
  Future<void> stop() async {
    running = false;
    if (!stopped.isCompleted) stopped.complete();
  }
}

final class _Room implements HuddleRoom {
  final _changes = StreamController<HuddleRoomChange>.broadcast(sync: true);
  final applied = Completer<void>();
  final closed = Completer<void>();
  final muteChanges = <bool>[];
  var connects = 0;

  @override
  DateTime? admissionDeadline;

  @override
  List<String> get pubkeys => ['owner', 'someone'];

  @override
  Map<String, double> get speakers => {'someone': 0.5};

  @override
  Stream<HuddleRoomChange> get changes => _changes.stream;

  void emit(HuddleRoomChange change) => _changes.add(change);

  @override
  Future<void> connect(HuddleGrant grant) async => connects++;

  @override
  Future<void> setMuted(bool muted) async {
    muteChanges.add(muted);
    if (!applied.isCompleted) applied.complete();
  }

  @override
  Future<void> close() async {
    if (!closed.isCompleted) closed.complete();
    // A room may close from its own synchronous change listener.
    scheduleMicrotask(() => unawaited(_changes.close()));
  }
}
