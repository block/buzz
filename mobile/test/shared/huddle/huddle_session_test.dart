import 'dart:async';

import 'package:buzz/features/age_gate/age_signal_provider.dart';
import 'package:buzz/shared/huddle/huddle.dart';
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

HuddleGrant _grant(String room) => HuddleGrant(
  url: 'wss://livekit.example',
  token: 'test-grant',
  room: room,
  admission: room,
  identity: 'owner:$room',
  deadline: DateTime.now().add(const Duration(hours: 1)),
);

final class _Harness {
  final age = _Age();
  final admissions = _Admissions();
  final audio = _Audio();
  final main = _Room();
  final side = _Room();
  late final container = ProviderContainer(
    overrides: [
      ageSignalProvider.overrideWith(() => age),
      huddleAdmissionProvider.overrideWithValue(admissions),
      huddlePlatformAudioProvider.overrideWithValue(() => audio),
      huddleRoomFactoryProvider.overrideWithValue(
        (publishOnly) => publishOnly ? side : main,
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
  final sideRequested = Completer<void>();
  final departures = <String>[];

  @override
  Future<HuddleGrant> join(
    HuddleConnectionParameters parameters, {
    String? startedEventId,
  }) async => _grant('main');

  @override
  Future<List<HuddleGrant>> sideRooms(
    HuddleConnectionParameters parameters,
    HuddleGrant main,
  ) async {
    if (!sideRequested.isCompleted) sideRequested.complete();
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
    unawaited(_changes.close());
  }
}
