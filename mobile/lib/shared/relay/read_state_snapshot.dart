import 'dart:convert';

import 'package:flutter/foundation.dart';

import 'package:nostr/nostr.dart' as nostr;

import '../crypto/event_signing.dart';
import 'nostr_models.dart';
import 'relay_client.dart';
import 'relay_query_response.dart';

/// Snapshot bytes, the authenticated scope they must match, and whether a
/// delta was requested.
typedef ReadStateSnapshotInput = ({
  Uint8List bytes,
  String? contentType,
  String viewer,
  String community,
  bool delta,
});

/// A validated envelope's events and the relay's cursor (null from a relay
/// that predates delta reads).
typedef ReadStateSnapshotEnvelope = ({List<NostrEvent> events, int? cursor});

/// Decodes and validates a complete snapshot or a delta.
typedef ReadStateSnapshotDecoder =
    Future<ReadStateSnapshotEnvelope> Function(ReadStateSnapshotInput input);

/// Where a read-state read left off, bound to the relay origin, author and
/// community it came from: a later read in the same scope can ask for only
/// what the relay received since.
typedef ReadStateCursor = ({
  String origin,
  String viewer,
  String community,
  int value,
});

/// A read-state read. A delta carries only events received after the cursor
/// it was asked from; it is evidence to merge, never a complete view, so it
/// proves nothing absent.
typedef ReadStateRead = ({
  List<NostrEvent> events,
  ReadStateCursor? cursor,
  bool delta,
});

/// Keeps snapshot parsing and Schnorr verification off the UI isolate.
Future<ReadStateSnapshotEnvelope> decodeReadStateSnapshot(
  ReadStateSnapshotInput input,
) => compute(validateReadStateSnapshot, input);

/// Hard bounds of the version-1 atomic snapshot protocol.
const readStateSnapshotMaxBytes = 8 * 1024 * 1024;

/// The events plus room for the snapshot envelope around them.
const readStateSnapshotMaxEnvelopeBytes = readStateSnapshotMaxBytes + 4096;
const readStateSnapshotMaxEvents = 4096;
final _hex64 = RegExp(r'^[0-9a-f]{64}$');
final _hex128 = RegExp(r'^[0-9a-f]{128}$');
final _uuid = RegExp(
  r'^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$',
);

const _notDiscovered = 'Atomic read-state snapshot not discovered';

/// The relay's stable error for a stored event it cannot read back.
const readStateSnapshotUnreadableError = 'read_state_snapshot_unreadable';

/// Whether a snapshot read failed in a way every retry repeats: the relay
/// offers no snapshot, the state exceeds its limits, or the relay cannot
/// read a stored event back. Anything else may be temporary.
bool isPermanentReadStateSnapshotError(Object error) {
  if (error is FormatException) return error.message == _notDiscovered;
  if (error is! RelayException) return false;
  if (error.statusCode == 413) return true;
  try {
    final body = jsonDecode(error.body);
    return error.statusCode == 503 &&
        body is Map &&
        body['error'] == readStateSnapshotUnreadableError;
  } on FormatException {
    return false;
  }
}

/// Requires explicit version-1 host-bound NIP-11 discovery, never a fallback.
String readStateSnapshotCommunity(Object? descriptor) {
  if (descriptor is! Map<String, dynamic> ||
      descriptor['version'] != 1 ||
      descriptor['community_id'] is! String ||
      !_uuid.hasMatch(descriptor['community_id'] as String)) {
    throw const FormatException(_notDiscovered);
  }
  return descriptor['community_id'] as String;
}

/// Whether a discovered descriptor offers delta reads (`received_after`).
bool readStateSnapshotOffersDelta(Object? descriptor) =>
    descriptor is Map<String, dynamic> && descriptor['delta'] == 1;

/// Validates the entire snapshot or delta atomically, on a worker isolate via
/// compute. No decryption or read-state namespace selection occurs in this
/// transport.
ReadStateSnapshotEnvelope validateReadStateSnapshot(
  ReadStateSnapshotInput input,
) {
  final raw = jsonDecode(
    relayResponseText(
      input.bytes,
      input.contentType,
      maxInflatedBytes: readStateSnapshotMaxEnvelopeBytes,
    ),
  );
  if (raw is! Map<String, dynamic> ||
      raw['read_state_snapshot'] != 1 ||
      raw['pubkey'] != input.viewer ||
      raw['community_id'] != input.community ||
      !(input.delta
          ? raw['delta'] == true &&
                !raw.containsKey('complete') &&
                raw['cursor'] is int
          : raw['complete'] == true &&
                !raw.containsKey('delta') &&
                raw['snapshot_id'] is String &&
                _hex64.hasMatch(raw['snapshot_id'] as String) &&
                (raw['cursor'] == null || raw['cursor'] is int)) ||
      (raw['cursor'] is int && (raw['cursor'] as int) < 0) ||
      raw['events'] is! List ||
      (raw['events'] as List).length > readStateSnapshotMaxEvents ||
      utf8.encode(jsonEncode(raw['events'])).length >
          readStateSnapshotMaxBytes) {
    throw const FormatException('Incomplete or mismatched read-state snapshot');
  }
  final coordinates = <String>{};
  final events = <NostrEvent>[];
  for (final value in raw['events'] as List) {
    try {
      if (value is! Map<String, dynamic>) {
        throw const FormatException('Invalid event object');
      }
      final event = NostrEvent.fromJson(value);
      if (!isAuthenticReadStateEvent(event, viewer: input.viewer)) {
        throw const FormatException('Invalid snapshot event');
      }
      // NIP-33 uses the first d tag, or the empty identifier if absent.
      var coordinate = '';
      for (final tag in event.tags) {
        if (tag.isNotEmpty && tag.first == 'd') {
          coordinate = tag.length > 1 ? tag[1] : '';
          break;
        }
      }
      if (!coordinates.add(coordinate)) {
        throw const FormatException('Duplicate snapshot coordinate');
      }
      events.add(event);
    } catch (_) {
      throw const FormatException('Invalid or duplicate snapshot event');
    }
  }
  return (events: events, cursor: raw['cursor'] as int?);
}

/// Whether [event] is a well-formed read-state event that [viewer] signed:
/// its kind, author, wire shape, canonical id and Schnorr signature.
bool isAuthenticReadStateEvent(NostrEvent event, {required String viewer}) {
  if (event.pubkey != viewer ||
      event.kind != 30078 ||
      !_hex64.hasMatch(event.id) ||
      !_hex64.hasMatch(event.pubkey) ||
      !_hex128.hasMatch(event.sig) ||
      event.createdAt < 0 ||
      event.createdAt > 9007199254740991) {
    return false;
  }
  // The package's verify:true additionally rejects timestamp zero, which
  // NIP-01 permits. Enforce wire shape above, canonical hash and signature
  // here without imposing that unrelated timestamp policy.
  try {
    return nostr.Event.fromMap(event.toJson(), verify: false).getEventId() ==
            event.id &&
        // Native libsecp256k1: the live path runs this on the UI isolate.
        verifySchnorrHex(
          publicKey: event.pubkey,
          messageHex: event.id,
          signature: event.sig,
        );
  } catch (_) {
    return false;
  }
}
