import 'dart:async';
import 'dart:convert';

import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:nostr/nostr.dart' as nostr;
import 'package:uuid/uuid.dart';

import '../crypto/event_signing.dart';
import '../relay/nostr_models.dart';
import '../relay/relay_provider.dart';
import '../relay/relay_session.dart';
import 'huddle_room.dart';

/// The Buzz relay and channels captured at the start of a huddle operation.
final class HuddleConnectionParameters {
  const HuddleConnectionParameters({
    required this.relayWebSocketUrl,
    required this.nsec,
    required this.parentChannelId,
    required this.ephemeralChannelId,
  });

  final String relayWebSocketUrl;
  final String nsec;
  final String parentChannelId;
  final String ephemeralChannelId;
}

abstract interface class HuddleAdmissionClient {
  Future<HuddleGrant> join(
    HuddleConnectionParameters parameters, {
    String? startedEventId,
  });
  Future<List<HuddleGrant>> sideRooms(
    HuddleConnectionParameters parameters,
    HuddleGrant main,
  );
  Future<void> leave(HuddleConnectionParameters parameters, HuddleGrant grant);
}

final class HuddleAdmissionException implements Exception {
  const HuddleAdmissionException(this.message);
  final String message;
}

const huddleSideRoomHintTopic = 'buzz.huddle.side-room';
const _huddleCommandKind = 24811;

final huddleAdmissionProvider = Provider<HuddleAdmissionClient>(
  (ref) => _RelayHuddleAdmission(ref.read(relaySessionProvider.notifier)),
);

final class _RelayHuddleAdmission implements HuddleAdmissionClient {
  const _RelayHuddleAdmission(this.relay);
  final RelaySessionNotifier relay;

  @override
  Future<HuddleGrant> join(
    HuddleConnectionParameters parameters, {
    String? startedEventId,
  }) async {
    final (reply, pubkey) = await _request(parameters, {
      'op': 'join',
      'parent_channel_id': parameters.parentChannelId,
      'started_event_id': ?startedEventId,
    }, retry: true);
    return _grant(reply['grant'], pubkey, parameters);
  }

  @override
  Future<List<HuddleGrant>> sideRooms(
    HuddleConnectionParameters parameters,
    HuddleGrant main,
  ) async {
    final (reply, pubkey) = await _request(parameters, {
      'op': 'side_rooms',
      'admission': main.admission,
    });
    final values = reply['grants'];
    if (values is! List) throw _invalidReply;
    final grants = <String, HuddleGrant>{};
    for (final value in values) {
      final grant = _grant(value, pubkey, parameters);
      if (grant.room == main.room ||
          grant.admission == main.admission ||
          grant.url != main.url ||
          grant.deadline.isAfter(main.deadline) ||
          grants.containsKey(grant.room)) {
        throw _invalidReply;
      }
      grants[grant.room] = grant;
    }
    return grants.values.toList(growable: false);
  }

  @override
  Future<void> leave(
    HuddleConnectionParameters parameters,
    HuddleGrant grant,
  ) async {
    await _request(parameters, {
      'op': 'leave',
      'admission': grant.admission,
      'room': grant.room,
    }, retry: true);
  }

  Future<(Map<String, dynamic>, String)> _request(
    HuddleConnectionParameters parameters,
    Map<String, Object> content, {
    bool retry = false,
  }) async {
    final scope = RelayConfig(
      baseUrl: parameters.relayWebSocketUrl,
      nsec: parameters.nsec,
    );
    final signed = signNostrEvent(
      kind: _huddleCommandKind,
      content: jsonEncode(content),
      tags: [
        ['h', parameters.ephemeralChannelId],
        ['request', const Uuid().v4()],
      ],
      secretKey: nostr.Nip19.decode(payload: parameters.nsec).data,
    );
    final event = NostrEvent.fromJson(signed.toMap());
    var reply = const <String, dynamic>{};
    try {
      reply = await relay.requestHuddle(event, scope);
    } on RelayAckLostError {
      if (!retry) rethrow;
      reply = await relay.requestHuddle(event, scope);
    } on TimeoutException {
      if (!retry) rethrow;
      reply = await relay.requestHuddle(event, scope);
    }
    if (reply['ok'] != true) {
      throw HuddleAdmissionException(switch (reply['code']) {
        'disabled' => 'Huddles are unavailable on this relay.',
        'not_found' => 'This Huddle is no longer available.',
        'not_member' => 'not a member',
        'denied' => 'Huddle access denied.',
        _ => 'Unable to get a Huddle admission.',
      });
    }
    return (reply, signed.pubkey);
  }
}

const _invalidReply = HuddleAdmissionException(
  'The relay returned an invalid Huddle admission.',
);

HuddleGrant _grant(
  Object? value,
  String pubkey,
  HuddleConnectionParameters parameters,
) {
  if (value
      case {
        'url': final String url,
        'token': final String token,
        'room': final String room,
        'admission': final String admission,
        'identity': final String identity,
        'deadline': final int deadline,
      }
      when token.isNotEmpty &&
          room.isNotEmpty &&
          admission.isNotEmpty &&
          identity == '$pubkey:$admission' &&
          deadline > 0 &&
          deadline < 8640000000000) {
    final uri = Uri.tryParse(url);
    if (uri != null &&
        uri.hasAuthority &&
        uri.host.isNotEmpty &&
        uri.userInfo.isEmpty &&
        !uri.hasQuery &&
        !uri.hasFragment &&
        (uri.scheme == 'wss' ||
            (uri.scheme == 'ws' &&
                Uri.parse(parameters.relayWebSocketUrl).scheme == 'ws'))) {
      return HuddleGrant(
        url: url,
        token: token,
        room: room,
        admission: admission,
        identity: identity,
        deadline: DateTime.fromMillisecondsSinceEpoch(
          deadline * 1000,
          isUtc: true,
        ),
      );
    }
  }
  throw _invalidReply;
}
