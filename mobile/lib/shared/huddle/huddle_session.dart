import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../features/age_gate/age_signal_provider.dart';
import '../relay/relay_provider.dart';
import 'huddle_admission.dart';
import 'huddle_room.dart';

enum HuddleSessionPhase {
  idle,
  requestingPermission,
  connecting,
  reconnecting,
  interrupted,
  connected,
  leaving,
  failed,
}

const _notProvided = Object();

@immutable
final class HuddleSessionState {
  final HuddleSessionPhase phase;
  final String? parentChannelId;
  final String? ephemeralChannelId;
  final String? startedEventId;
  final String? currentPubkey;
  final bool isCreator;

  /// Whether the audio relay admitted this identity during this session.
  final bool wasAdmitted;
  final bool isMuted;
  final bool isSpeakerEnabled;
  final int participantCount;
  final List<String> participantPubkeys;
  final Set<String> activeSpeakerPubkeys;
  final Map<String, double> speakerLevels;
  final String? issue;
  final String? error;

  /// Whether the current [HuddleSessionPhase.failed] state was caused by a
  /// denied microphone permission. On iOS a denied permission is not
  /// re-prompted, so a blind retry deterministically fails again — the UI
  /// uses this to offer an OS-settings recovery path instead of a bare retry.
  final bool microphonePermissionRequired;

  const HuddleSessionState({
    required this.phase,
    this.parentChannelId,
    this.ephemeralChannelId,
    this.startedEventId,
    this.currentPubkey,
    this.isCreator = false,
    this.wasAdmitted = false,
    this.isMuted = false,
    this.isSpeakerEnabled = false,
    this.participantCount = 0,
    this.participantPubkeys = const [],
    this.activeSpeakerPubkeys = const {},
    this.speakerLevels = const {},
    this.issue,
    this.error,
    this.microphonePermissionRequired = false,
  });

  static const idle = HuddleSessionState(phase: HuddleSessionPhase.idle);

  bool get isConnected => phase == HuddleSessionPhase.connected;

  bool get isInSession => switch (phase) {
    HuddleSessionPhase.requestingPermission ||
    HuddleSessionPhase.connecting ||
    HuddleSessionPhase.reconnecting ||
    HuddleSessionPhase.interrupted ||
    HuddleSessionPhase.connected ||
    HuddleSessionPhase.leaving => true,
    HuddleSessionPhase.idle || HuddleSessionPhase.failed => false,
  };

  HuddleSessionState copyWith({
    HuddleSessionPhase? phase,
    Object? parentChannelId = _notProvided,
    Object? ephemeralChannelId = _notProvided,
    Object? startedEventId = _notProvided,
    Object? currentPubkey = _notProvided,
    bool? isCreator,
    bool? wasAdmitted,
    bool? isMuted,
    bool? isSpeakerEnabled,
    int? participantCount,
    List<String>? participantPubkeys,
    Set<String>? activeSpeakerPubkeys,
    Map<String, double>? speakerLevels,
    Object? issue = _notProvided,
    Object? error = _notProvided,
    bool? microphonePermissionRequired,
  }) => HuddleSessionState(
    phase: phase ?? this.phase,
    parentChannelId: parentChannelId == _notProvided
        ? this.parentChannelId
        : parentChannelId as String?,
    ephemeralChannelId: ephemeralChannelId == _notProvided
        ? this.ephemeralChannelId
        : ephemeralChannelId as String?,
    startedEventId: startedEventId == _notProvided
        ? this.startedEventId
        : startedEventId as String?,
    currentPubkey: currentPubkey == _notProvided
        ? this.currentPubkey
        : currentPubkey as String?,
    isCreator: isCreator ?? this.isCreator,
    wasAdmitted: wasAdmitted ?? this.wasAdmitted,
    isMuted: isMuted ?? this.isMuted,
    isSpeakerEnabled: isSpeakerEnabled ?? this.isSpeakerEnabled,
    participantCount: participantCount ?? this.participantCount,
    participantPubkeys: participantPubkeys ?? this.participantPubkeys,
    activeSpeakerPubkeys: activeSpeakerPubkeys ?? this.activeSpeakerPubkeys,
    speakerLevels: speakerLevels ?? this.speakerLevels,
    issue: issue == _notProvided ? this.issue : issue as String?,
    error: error == _notProvided ? this.error : error as String?,
    microphonePermissionRequired:
        microphonePermissionRequired ?? this.microphonePermissionRequired,
  );
}

final huddleRoomFactoryProvider = Provider<HuddleRoom Function(bool)>((ref) {
  return (publishOnly) => LiveKitHuddleRoom(
    publishOnly: publishOnly,
    hintTopic: huddleSideRoomHintTopic,
  );
});

final huddlePlatformAudioProvider = Provider<HuddlePlatformAudio Function()>(
  (_) => LiveKitHuddlePlatformAudio.new,
);

final huddleSessionProvider =
    NotifierProvider<HuddleSessionNotifier, HuddleSessionState>(
      HuddleSessionNotifier.new,
    );

/// Owns the active main room and its dependent microphone-only rooms.
final class HuddleSessionNotifier extends Notifier<HuddleSessionState> {
  _HuddleCall? _call;
  HuddlePlatformAudio? _lastAudio;
  Future<void> _closing = Future.value();
  var _ageRestricted = false;

  @override
  HuddleSessionState build() {
    _ageRestricted = ref.watch(ageSignalProvider) == AgeSignalState.restricted;
    ref.listen(relayConfigProvider, (previous, next) {
      if (previous != null && !previous.isSameCommunity(next)) {
        unawaited(_retire());
        state = HuddleSessionState.idle;
      }
    });
    ref.onDispose(() => unawaited(_retire()));
    return HuddleSessionState.idle;
  }

  Future<void> join(
    HuddleConnectionParameters parameters, {
    String? currentPubkey,
    bool isCreator = false,
    String? startedEventId,
  }) async {
    if (_ageRestricted) {
      throw StateError('Huddle unavailable while age-restricted');
    }
    if (state.isInSession) {
      if (state.ephemeralChannelId != parameters.ephemeralChannelId) {
        state = state.copyWith(
          error: 'Leave the current Huddle before joining another one.',
        );
      }
      return;
    }

    final call = _HuddleCall(
      parameters,
      ref.read(huddlePlatformAudioProvider)(),
      ref.read(huddleAdmissionProvider),
      ref.read(huddleRoomFactoryProvider),
    );
    _call = call;
    _lastAudio = call.audio;
    state = HuddleSessionState(
      phase: HuddleSessionPhase.requestingPermission,
      parentChannelId: parameters.parentChannelId,
      ephemeralChannelId: parameters.ephemeralChannelId,
      startedEventId: startedEventId,
      currentPubkey: currentPubkey?.toLowerCase(),
      isCreator: isCreator,
    );
    try {
      await _closing;
      if (!_current(call)) return;
      final allowed = await call.audio.requestMicrophone();
      if (!_current(call)) return;
      if (!allowed) {
        await _fail(
          call,
          'Allow microphone access to join the Huddle.',
          permissionRequired: true,
        );
        return;
      }
      state = state.copyWith(phase: HuddleSessionPhase.connecting);
      final grant = await call.admissions.join(
        parameters,
        startedEventId: startedEventId,
      );
      if (!_current(call)) {
        call.release(grant);
        return;
      }
      call.grant = grant;
      final remaining = grant.deadline.difference(DateTime.now());
      if (remaining <= Duration.zero) {
        await _fail(call, 'This Huddle admission expired.');
        return;
      }
      call.expiry = Timer(
        remaining,
        () => unawaited(_fail(call, 'This Huddle admission expired.')),
      );

      call.audioStart = call.audio.start();
      await call.audioStart;
      if (!_current(call)) return;
      final room = call.createRoom(false);
      call.main = room;
      call.mainChanges = room.changes.listen(
        (change) => _mainChanged(call, change),
      );
      await room.connect(grant);
      if (!_current(call)) return;
      await room.setMuted(state.isMuted);
      if (!_current(call)) return;
      state = state.copyWith(
        phase: HuddleSessionPhase.connected,
        wasAdmitted: true,
      );
      _updateRoster(call);
      _queueSideRefresh(call);
    } on HuddleAdmissionException catch (error) {
      await _fail(call, error.message);
    } catch (_) {
      await _fail(call, 'Unable to connect to the Huddle.');
    }
  }

  Future<bool> openMicrophoneSettings() =>
      (_call?.audio ?? _lastAudio ?? ref.read(huddlePlatformAudioProvider)())
          .openSettings();

  Future<void> setMuted(bool muted) async {
    final call = _call;
    if (call == null || !state.isConnected || state.isMuted == muted) return;
    state = state.copyWith(isMuted: muted);
    // Each Room serializes its own publication changes. Calling both in the
    // same turn prevents one Room's network operation delaying the other.
    try {
      await Future.wait([
        call.main!.setMuted(muted),
        for (final side in call.sides.values)
          if (side.ready) side.room.setMuted(muted),
      ]);
    } catch (_) {
      await _fail(call, 'Unable to apply the microphone setting.');
    }
  }

  Future<void> setSpeakerEnabled(bool enabled) async {
    final call = _call;
    if (call == null || !state.isConnected) return;
    try {
      await call.audio.setSpeaker(enabled);
      if (_current(call)) state = state.copyWith(isSpeakerEnabled: enabled);
    } catch (_) {
      if (_current(call)) {
        state = state.copyWith(issue: 'Unable to change the audio route.');
      }
    }
  }

  Future<void> leave() async {
    if (state.phase == HuddleSessionPhase.idle ||
        state.phase == HuddleSessionPhase.leaving) {
      return;
    }
    state = state.copyWith(phase: HuddleSessionPhase.leaving, error: null);
    try {
      await _retire();
    } finally {
      if (ref.mounted && state.phase == HuddleSessionPhase.leaving) {
        state = HuddleSessionState.idle;
      }
    }
  }

  void _mainChanged(_HuddleCall call, HuddleRoomChange change) {
    if (!_current(call)) return;
    switch (change) {
      case HuddleRoomChange.roster:
        if (state.isConnected) _updateRoster(call);
      case HuddleRoomChange.speakers:
        if (!state.isConnected) return;
        final levels = call.main!.speakers;
        state = state.copyWith(
          activeSpeakerPubkeys: Set.unmodifiable(levels.keys),
          speakerLevels: Map.unmodifiable(levels),
        );
      case HuddleRoomChange.reconnecting:
        if (state.isConnected) {
          state = state.copyWith(
            phase: HuddleSessionPhase.reconnecting,
            activeSpeakerPubkeys: const {},
            speakerLevels: const {},
          );
        }
      case HuddleRoomChange.reconnected:
        if (state.phase == HuddleSessionPhase.reconnecting) {
          state = state.copyWith(phase: HuddleSessionPhase.connected);
        }
        _updateRoster(call);
        _queueSideRefresh(call);
      case HuddleRoomChange.closed:
        unawaited(_fail(call, 'The Huddle connection ended.'));
      case HuddleRoomChange.hint:
        _queueSideRefresh(call);
    }
  }

  void _updateRoster(_HuddleCall call) {
    final pubkeys = call.main!.pubkeys;
    state = state.copyWith(
      participantCount: pubkeys.length,
      participantPubkeys: List.unmodifiable(pubkeys),
    );
  }

  void _queueSideRefresh(_HuddleCall call) {
    if (!state.isConnected) return;
    call.sideRefreshRequested = true;
    if (call.sideRefreshRunning) return;
    call.sideRefreshRunning = true;
    unawaited(_refreshSides(call));
  }

  Future<void> _refreshSides(_HuddleCall call) async {
    try {
      while (_current(call) && call.sideRefreshRequested) {
        call.sideRefreshRequested = false;
        final grants = await call.admissions.sideRooms(
          call.parameters,
          call.grant!,
        );
        if (!_current(call)) return;
        for (final room in call.sides.keys.toList()) {
          if (grants.every((grant) => grant.room != room)) {
            await call.closeSide(room);
          }
        }
        for (final grant in grants) {
          if (!_current(call)) return;
          if (call.sides.containsKey(grant.room)) continue;
          final remaining = grant.deadline.difference(DateTime.now());
          if (remaining <= Duration.zero) continue;
          final side = _HuddleSideRoom(call.createRoom(true));
          call.sides[grant.room] = side;
          side.expiry = Timer(
            remaining,
            () => _endSide(call, grant.room, side),
          );
          side.changes = side.room.changes.listen((change) {
            if (change == HuddleRoomChange.closed) {
              _endSide(call, grant.room, side);
            }
          });
          try {
            await side.room.connect(grant);
            if (!_current(call)) return;
            if (call.sides[grant.room] != side) continue;
            side.ready = true;
            await side.room.setMuted(state.isMuted);
          } catch (_) {
            if (call.sides[grant.room] == side)
              await call.closeSide(grant.room);
            rethrow;
          }
        }
      }
    } catch (_) {
      if (_current(call)) {
        state = state.copyWith(issue: 'Agent audio is unavailable.');
      }
    } finally {
      call.sideRefreshRunning = false;
    }
  }

  void _endSide(_HuddleCall call, String room, _HuddleSideRoom side) {
    if (!_current(call) || call.sides[room] != side) return;
    unawaited(
      call.closeSide(room).onError((_, _) {
        debugPrint('Unable to finish agent audio cleanup.');
      }),
    );
    state = state.copyWith(issue: 'Agent audio is unavailable.');
  }

  bool _current(_HuddleCall call) => ref.mounted && identical(_call, call);

  Future<void> _fail(
    _HuddleCall call,
    String message, {
    bool permissionRequired = false,
  }) async {
    if (!_current(call)) return;
    final closing = _retire();
    state = state.copyWith(
      phase: HuddleSessionPhase.failed,
      error: message,
      microphonePermissionRequired: permissionRequired,
    );
    await closing;
  }

  Future<void> _retire() {
    final call = _call;
    _call = null;
    if (call == null) return _closing;
    return _closing = call.close().onError((_, _) {
      debugPrint('Unable to finish Huddle cleanup.');
    });
  }
}

final class _HuddleCall {
  _HuddleCall(this.parameters, this.audio, this.admissions, this.createRoom);
  final HuddleConnectionParameters parameters;
  final HuddlePlatformAudio audio;
  final HuddleAdmissionClient admissions;
  final HuddleRoom Function(bool) createRoom;
  HuddleGrant? grant;
  HuddleRoom? main;
  Future<void>? audioStart;
  StreamSubscription<HuddleRoomChange>? mainChanges;
  Timer? expiry;
  final sides = <String, _HuddleSideRoom>{};
  bool sideRefreshRequested = false;
  bool sideRefreshRunning = false;

  Future<void> closeSide(String key) async {
    final side = sides.remove(key);
    if (side == null) return;
    side.expiry?.cancel();
    _cancel(side.changes);
    await side.room.close();
  }

  Future<void> close() async {
    expiry?.cancel();
    _cancel(mainChanges);
    try {
      await Future.wait([
        for (final key in sides.keys.toList()) closeSide(key),
        if (main case final room?) room.close(),
      ]);
    } finally {
      try {
        if (audioStart case final start?) {
          try {
            await start;
          } finally {
            await audio.stop();
          }
        }
      } finally {
        if (grant case final admission?) release(admission);
      }
    }
  }

  void _cancel(StreamSubscription<HuddleRoomChange>? subscription) {
    if (subscription != null) {
      unawaited(
        subscription.cancel().onError((_, _) {
          debugPrint('Unable to detach a Huddle room listener.');
        }),
      );
    }
  }

  void release(HuddleGrant grant) {
    // Local capture is already stopped. A dead relay cannot keep it open.
    unawaited(
      admissions.leave(parameters, grant).onError((_, _) {
        debugPrint('Unable to release the Huddle admission.');
      }),
    );
  }
}

final class _HuddleSideRoom {
  _HuddleSideRoom(this.room);
  final HuddleRoom room;
  Timer? expiry;
  StreamSubscription<HuddleRoomChange>? changes;
  bool ready = false;
}
