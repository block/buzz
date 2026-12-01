import 'dart:async';

import 'package:clock/clock.dart';
import 'package:flutter/foundation.dart';
import 'package:http/http.dart' as http;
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
const _agentAudioIssue = 'Agent audio is unavailable.';
const _firstSideRetry = Duration(seconds: 1);
const _lastSideRetry = Duration(seconds: 30);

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
      final grant = await call.admissions.join(parameters);
      if (!_current(call)) {
        call.release(grant);
        return;
      }
      call.grant = grant;
      if (!grant.deadline.isAfter(clock.now())) {
        await _fail(call, 'This Huddle admission expired.');
        return;
      }
      _setDeadline(call, grant.deadline);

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
      if (!call.deadline!.isAfter(clock.now())) {
        await _fail(call, 'This Huddle admission expired.');
        return;
      }
      await room.setMuted(state.isMuted);
      if (!_current(call)) return;
      state = state.copyWith(
        phase: HuddleSessionPhase.connected,
        wasAdmitted: true,
      );
      _scheduleRenewal(call, call.deadline!.difference(clock.now()) ~/ 2);
      _updateRoster(call);
      _queueSideRefresh(call);
    } on HuddleAdmissionException catch (error) {
      await _fail(call, error.message);
    } catch (_) {
      await _fail(call, 'Unable to connect to the Huddle.');
    }
  }

  void _setDeadline(_HuddleCall call, DateTime deadline) {
    call.deadline = deadline;
    call.expiry?.cancel();
    call.expiry = Timer(
      deadline.difference(clock.now()),
      () => unawaited(_fail(call, 'This Huddle admission expired.')),
    );
  }

  void _scheduleRenewal(_HuddleCall call, Duration delay) {
    const minimum = Duration(seconds: 1);
    if (delay < minimum) delay = minimum;
    if (delay >= call.deadline!.difference(clock.now())) return;
    call.renewal = Timer(delay, () {
      if (_current(call) && call.deadline!.isAfter(clock.now())) {
        call.renewing = _renewLease(call);
      }
    });
  }

  Future<void> _renewLease(_HuddleCall call) async {
    Duration? retry;
    try {
      final renewed = await call.admissions.renew(call.parameters, call.grant!);
      if (!_current(call) || !call.deadline!.isAfter(clock.now())) return;
      final unchanged = renewed.isAtSameMomentAs(call.deadline!);
      _setDeadline(call, renewed);
      _scheduleRenewal(
        call,
        unchanged
            ? const Duration(seconds: 5)
            : renewed.difference(clock.now()) ~/ 2,
      );
      return;
    } on HuddleAdmissionException catch (error) {
      retry = error.retryAfter;
    } on TimeoutException {
      retry = const Duration(seconds: 5);
    } on http.ClientException {
      retry = const Duration(seconds: 5);
    } catch (_) {
      // The current lease still applies if the relay cannot confirm renewal.
    }
    if (_current(call) && retry != null) _scheduleRenewal(call, retry);
  }

  Future<bool> openMicrophoneSettings() =>
      (_call?.audio ?? _lastAudio ?? ref.read(huddlePlatformAudioProvider)())
          .openSettings();

  Future<void> setMuted(bool muted) async {
    final call = _call;
    final reconnecting = state.phase == HuddleSessionPhase.reconnecting;
    if (call == null ||
        !(state.isConnected || reconnecting) ||
        state.isMuted == muted) {
      return;
    }
    state = state.copyWith(isMuted: muted);
    // Each Room serializes its own publication changes. Calling both in the
    // same turn prevents one Room's network operation delaying the other.
    // Side rooms stay live while main reconnects; main applies on resume.
    try {
      await Future.wait([
        if (!reconnecting) call.main!.setMuted(muted),
        for (final side in call.sides.values)
          if (side.ready) side.room.setMuted(muted),
      ]);
    } catch (_) {
      await _fail(call, 'Unable to apply the microphone setting.');
    }
  }

  Future<void> setSpeakerEnabled(bool enabled) async {
    final call = _call;
    if (call == null ||
        !(state.isConnected ||
            state.phase == HuddleSessionPhase.reconnecting)) {
      return;
    }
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
          unawaited(_resumeMute(call));
        }
        _updateRoster(call);
        _queueSideRefresh(call);
      case HuddleRoomChange.closed:
        unawaited(_fail(call, 'The Huddle connection ended.'));
      case HuddleRoomChange.hint:
        _queueSideRefresh(call);
      case HuddleRoomChange.deadline:
        break;
    }
  }

  Future<void> _resumeMute(_HuddleCall call) async {
    try {
      await call.main!.setMuted(state.isMuted);
    } catch (_) {
      await _fail(call, 'Unable to apply the microphone setting.');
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
    // A pending retry honours its delay; it drains this request when it fires.
    if (call.sideRefreshRunning || (call.sideRetry?.isActive ?? false)) return;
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
          final remaining = grant.deadline.difference(clock.now());
          if (remaining <= Duration.zero) continue;
          final side = _HuddleSideRoom(call.createRoom(true));
          call.sides[grant.room] = side;
          _setSideDeadline(call, grant.room, side, grant.deadline);
          side.changes = side.room.changes.listen((change) {
            if (change == HuddleRoomChange.closed) {
              unawaited(_endSide(call, grant.room, side, retry: true));
            } else if (change == HuddleRoomChange.deadline ||
                change == HuddleRoomChange.reconnected) {
              if (!_current(call) || call.sides[grant.room] != side) return;
              if (side.room.admissionDeadline case final deadline?) {
                _setSideDeadline(call, grant.room, side, deadline);
              }
            }
          });
          try {
            await side.room.connect(grant);
            if (!_current(call)) return;
            if (call.sides[grant.room] != side) continue;
            final deadline = side.room.admissionDeadline ?? grant.deadline;
            if (!deadline.isAfter(clock.now())) {
              await _endSide(call, grant.room, side);
              continue;
            }
            _setSideDeadline(call, grant.room, side, deadline);
            side.ready = true;
            await side.room.setMuted(state.isMuted);
          } catch (_) {
            if (call.sides[grant.room] == side) {
              await call.closeSide(grant.room);
            }
            rethrow;
          }
        }
        call.sideBackoff = _firstSideRetry;
        if (_current(call) && state.issue == _agentAudioIssue) {
          state = state.copyWith(issue: null);
        }
      }
    } catch (error) {
      if (_current(call)) {
        state = state.copyWith(issue: _agentAudioIssue);
        // A refusal without Retry-After is final for this admission.
        if (error case HuddleAdmissionException(retryAfter: null)) return;
        _retrySides(
          call,
          error is HuddleAdmissionException ? error.retryAfter : null,
        );
      }
    } finally {
      call.sideRefreshRunning = false;
    }
  }

  /// Rediscover side rooms with bounded backoff while the call is current.
  /// The retry also drains a hint that arrived during the failed attempt.
  void _retrySides(_HuddleCall call, [Duration? retryAfter]) {
    if (!_current(call) || (call.sideRetry?.isActive ?? false)) return;
    final delay = retryAfter ?? call.sideBackoff;
    final next = call.sideBackoff * 2;
    call.sideBackoff = next < _lastSideRetry ? next : _lastSideRetry;
    call.sideRetry = Timer(delay, () => _queueSideRefresh(call));
  }

  void _setSideDeadline(
    _HuddleCall call,
    String room,
    _HuddleSideRoom side,
    DateTime deadline,
  ) {
    side.expiry?.cancel();
    side.expiry = Timer(deadline.difference(clock.now()), () {
      unawaited(_endSide(call, room, side, refresh: true));
    });
  }

  Future<void> _endSide(
    _HuddleCall call,
    String room,
    _HuddleSideRoom side, {
    bool refresh = false,
    bool retry = false,
  }) async {
    if (!_current(call) || call.sides[room] != side) return;
    state = state.copyWith(issue: _agentAudioIssue);
    try {
      await call.closeSide(room);
    } catch (_) {
      debugPrint('Unable to finish agent audio cleanup.');
      return;
    }
    if (refresh && _current(call)) _queueSideRefresh(call);
    if (retry) _retrySides(call);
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
  DateTime? deadline;
  Timer? expiry;
  Timer? renewal;
  Future<void>? renewing;
  final sides = <String, _HuddleSideRoom>{};
  bool sideRefreshRequested = false;
  bool sideRefreshRunning = false;
  Timer? sideRetry;
  Duration sideBackoff = _firstSideRetry;

  Future<void> closeSide(String key) async {
    final side = sides.remove(key);
    if (side == null) return;
    side.expiry?.cancel();
    _cancel(side.changes);
    await side.room.close();
  }

  Future<void> close() async {
    expiry?.cancel();
    renewal?.cancel();
    sideRetry?.cancel();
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
      _leaveAfterRenewal(grant).onError((_, _) {
        debugPrint('Unable to release the Huddle admission.');
      }),
    );
  }

  Future<void> _leaveAfterRenewal(HuddleGrant grant) async {
    // Let a request already in flight settle before sending leave. Media
    // cleanup and the UI never wait for either request.
    if (renewing case final pending?) await pending;
    await admissions.leave(parameters, grant);
  }
}

final class _HuddleSideRoom {
  _HuddleSideRoom(this.room);
  final HuddleRoom room;
  Timer? expiry;
  StreamSubscription<HuddleRoomChange>? changes;
  bool ready = false;
}
