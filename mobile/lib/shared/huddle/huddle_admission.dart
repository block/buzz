import 'dart:convert';

import 'package:hooks_riverpod/hooks_riverpod.dart';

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
    });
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
    });
  }

  Future<(Map<String, dynamic>, String)> _request(
    HuddleConnectionParameters parameters,
    Map<String, Object> content,
  ) async {
    final scope = RelayConfig(
      baseUrl: parameters.relayWebSocketUrl,
      nsec: parameters.nsec,
    );
    final (response, pubkey) = await relay.requestHuddle(
      scope,
      parameters.ephemeralChannelId,
      content,
    );
    final success = response.statusCode >= 200 && response.statusCode < 300;
    final Object? decoded;
    try {
      decoded = jsonDecode(utf8.decode(response.bodyBytes));
    } on FormatException {
      if (success) throw _invalidReply;
      throw _requestError(response.statusCode, null);
    }
    if (decoded is! Map<String, dynamic>) {
      if (success) throw _invalidReply;
      throw _requestError(response.statusCode, null);
    }
    if (!success || decoded['ok'] != true) {
      throw _requestError(response.statusCode, decoded['code']);
    }
    return (decoded, pubkey);
  }
}

HuddleAdmissionException _requestError(int status, Object? code) =>
    HuddleAdmissionException(switch ((status, code)) {
      (_, 'disabled') => 'Huddles are unavailable on this relay.',
      (_, 'not_found') => 'This Huddle is no longer available.',
      (_, 'not_member') => 'not a member',
      (401 || 403, _) || (_, 'denied') => 'Huddle access denied.',
      _ => 'Unable to get a Huddle admission.',
    });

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
