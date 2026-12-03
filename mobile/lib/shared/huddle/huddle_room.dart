import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:livekit_client/livekit_client.dart' as lk;
import 'package:permission_handler/permission_handler.dart';

/// One room-bound admission issued by the active Buzz relay.
final class HuddleGrant {
  const HuddleGrant({
    required this.url,
    required this.token,
    required this.room,
    required this.admission,
    required this.identity,
    required this.deadline,
  });

  final String url;
  final String token;
  final String room;
  final String admission;
  final String identity;
  final DateTime deadline;
}

DateTime? huddleDeadline(int seconds) => seconds > 0 && seconds < 8640000000000
    ? DateTime.fromMillisecondsSinceEpoch(seconds * 1000, isUtc: true)
    : null;

enum HuddleRoomChange {
  roster,
  speakers,
  reconnecting,
  reconnected,
  closed,
  hint,
  deadline,
}

/// Media boundary for one independently owned LiveKit Room.
abstract interface class HuddleRoom {
  Stream<HuddleRoomChange> get changes;
  List<String> get pubkeys;
  Map<String, double> get speakers;
  DateTime? get admissionDeadline;
  Future<void> connect(HuddleGrant grant);
  Future<void> setMuted(bool muted);
  Future<void> close();
}

abstract interface class HuddlePlatformAudio {
  Future<bool> requestMicrophone();
  Future<bool> openSettings();
  Future<void> start();
  Future<void> setSpeaker(bool enabled);
  Future<void> stop();
}

final class LiveKitHuddleRoom implements HuddleRoom {
  LiveKitHuddleRoom({required bool publishOnly, required String hintTopic})
    : _publishOnly = publishOnly,
      _room = lk.Room() {
    _listener = _room.createListener()
      ..on<lk.ParticipantConnectedEvent>(
        (_) => _changes.add(HuddleRoomChange.roster),
      )
      ..on<lk.ParticipantDisconnectedEvent>(
        (_) => _changes.add(HuddleRoomChange.roster),
      )
      ..on<lk.ActiveSpeakersChangedEvent>(
        (_) => _changes.add(HuddleRoomChange.speakers),
      )
      ..on<lk.RoomReconnectingEvent>(
        (_) => _changes.add(HuddleRoomChange.reconnecting),
      )
      ..on<lk.RoomResumingEvent>(
        (_) => _changes.add(HuddleRoomChange.reconnecting),
      )
      ..on<lk.RoomReconnectedEvent>(
        (_) => _changes.add(HuddleRoomChange.reconnected),
      )
      ..on<lk.RoomDisconnectedEvent>((_) {
        if (_joined) _changes.add(HuddleRoomChange.closed);
      })
      ..on<lk.ParticipantAttributesChanged>((event) {
        if (_publishOnly &&
            event.participant == _room.localParticipant &&
            _deadlineAttributes.any(event.attributes.containsKey)) {
          _changes.add(HuddleRoomChange.deadline);
        }
      })
      ..on<lk.DataReceivedEvent>((event) {
        if (!_publishOnly && event.topic == hintTopic && event.data.isEmpty) {
          _changes.add(HuddleRoomChange.hint);
        }
      });
  }

  // A side seat also carries its agent's lease; the seat ends at the earlier.
  static const _deadlineAttributes = ['buzz.deadline', 'buzz.agent.deadline'];

  final bool _publishOnly;
  final lk.Room _room;
  late final lk.EventsListener<lk.RoomEvent> _listener;
  final _changes = StreamController<HuddleRoomChange>.broadcast();
  Future<void>? _closing;
  bool _joined = false;
  lk.LocalAudioTrack? _microphone;
  // A mute failure retires this room. Propagate it to queued changes so a
  // pending unmute cannot restart audio while the session closes the room.
  Future<void> _muteChange = Future.value();

  @override
  Stream<HuddleRoomChange> get changes => _changes.stream;

  @override
  List<String> get pubkeys => [
    if (_room.localParticipant?.identity case final identity?)
      ?huddleParticipantPubkey(identity),
    for (final identity in _room.remoteParticipants.keys)
      ?huddleParticipantPubkey(identity),
  ];

  @override
  Map<String, double> get speakers {
    final levels = <String, double>{};
    for (final participant in _room.activeSpeakers) {
      final pubkey = huddleParticipantPubkey(participant.identity);
      if (pubkey != null && (levels[pubkey] ?? 0) < participant.audioLevel) {
        levels[pubkey] = participant.audioLevel;
      }
    }
    return levels;
  }

  @override
  DateTime? get admissionDeadline {
    final attributes = _room.localParticipant?.attributes ?? const {};
    int? seconds;
    for (final key in _deadlineAttributes) {
      final value = attributes[key];
      if (value == null) continue;
      final parsed = int.tryParse(value);
      if (parsed == null) return null;
      if (seconds == null || parsed < seconds) seconds = parsed;
    }
    return seconds == null ? null : huddleDeadline(seconds);
  }

  @override
  Future<void> connect(HuddleGrant grant) async {
    await _room.connect(
      grant.url,
      grant.token,
      connectOptions: lk.ConnectOptions(autoSubscribe: !_publishOnly),
    );
    // Never publish if the returned enrollment does not match the relay grant.
    if (_room.name != grant.room ||
        _room.localParticipant?.identity != grant.identity) {
      throw StateError('Huddle admission did not match the connected room.');
    }
    _joined = true;
  }

  @override
  Future<void> setMuted(bool muted) =>
      _muteChange = _muteChange.then((_) => _applyMute(muted));

  Future<void> _applyMute(bool muted) async {
    if (_closing != null) return;
    // Full reconnect clears the publication map and republishes the same
    // track. Mute its local sender even while the SDK publish queue is busy.
    final track = _microphone;
    if (track != null && track.isActive) {
      if (muted) {
        await track.mute(stopOnMute: false);
      } else {
        await track.unmute(stopOnMute: false);
      }
      return;
    }
    final participant = _room.localParticipant;
    if (participant == null) throw StateError('Huddle room is disconnected.');
    final publication = await participant.setMicrophoneEnabled(
      !muted,
      audioCaptureOptions: const lk.AudioCaptureOptions(
        stopAudioCaptureOnMute: false,
      ),
    );
    _microphone = publication?.track as lk.LocalAudioTrack?;
  }

  @override
  Future<void> close() => _closing ??= _close();

  Future<void> _close() async {
    try {
      await _room.dispose();
    } finally {
      await _listener.dispose();
      unawaited(_changes.close());
    }
  }
}

final class LiveKitHuddlePlatformAudio implements HuddlePlatformAudio {
  static const _service = MethodChannel('buzz/huddle_service');

  bool get _android => defaultTargetPlatform == TargetPlatform.android;

  @override
  Future<bool> requestMicrophone() async =>
      (await Permission.microphone.request()).isGranted;

  @override
  Future<bool> openSettings() => openAppSettings();

  @override
  Future<void> start() async {
    if (_android) {
      await _service.invokeMethod<void>('start');
      // The pinned SDK's manual session keeps Android routing alive across
      // either Room's teardown.
      // ignore: experimental_member_use
      await lk.AudioManager.instance.setAudioSessionOptions(
        // ignore: experimental_member_use
        const lk.AudioSessionOptions.communication(),
      );
    }
    await setSpeaker(false);
  }

  @override
  Future<void> setSpeaker(bool enabled) =>
      lk.AudioManager.instance.setSpeakerOutputPreferred(enabled);

  @override
  Future<void> stop() async {
    if (!_android) return;
    try {
      // ignore: experimental_member_use
      await lk.AudioManager.instance.deactivateAudioSession();
    } finally {
      await _service.invokeMethod<void>('stop');
    }
  }
}

final _identity = RegExp(r'^([a-f0-9]{64}):[^:]+$');

String? huddleParticipantPubkey(String identity) =>
    _identity.firstMatch(identity)?.group(1);
