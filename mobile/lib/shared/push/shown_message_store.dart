import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:path_provider/path_provider.dart';

/// How far before the newest shown message a message may be and still be
/// shown. Wakes can be handled out of order, and the relay accepts a
/// `created_at` up to 15 minutes off, so a new message can carry an earlier
/// time than one already shown. Anything older is history. This is the same
/// window the iOS notification cache uses (`presentationReorderWindow`).
const shownMessageReorderWindow = Duration(minutes: 15);

/// Opens the shown-message record that the app and background wakes share.
Future<ShownMessageStore> openShownMessageStore() async {
  final support = await getApplicationSupportDirectory();
  return DirectoryShownMessageStore(
    Directory('${support.path}/shown_messages'),
  );
}

/// Opens the shown-message record for the app. Each caller opens it afresh,
/// so a failed open fails only that attempt and the caller's retry opens it
/// again.
final shownMessageStoreOpenerProvider =
    Provider<Future<ShownMessageStore> Function()>(
      (ref) => openShownMessageStore,
    );

/// Starts [communityId]'s shown-message record at the time its Android push
/// is set up, so a wake that comes long afterwards fetches from there and not
/// only from its last 15 minutes. With [restart], as when the user turns push
/// back on, it starts the record afresh even when one exists, so the first
/// wake doesn't reach back into the time push was off. It does nothing on
/// iOS, whose notification extension keeps its own record.
Future<void> recordAndroidPushBaseline(
  Future<ShownMessageStore> Function() openStore,
  String communityId, {
  bool restart = false,
  DateTime Function()? now,
}) async {
  if (defaultTargetPlatform != TargetPlatform.android) return;
  await (await openStore()).recordBaseline(
    communityId,
    (now ?? DateTime.now)(),
    restart: restart,
  );
}

/// The newest time recorded for a community, and whether that is only the
/// baseline enrollment set, with no shown message at or after it.
typedef ShownRecordNewest = ({DateTime at, bool baseline});

/// The record of messages already shown in a notification, or seen in the
/// app, so later wakes and the app don't notify for them again.
///
/// The background wake handler and the foreground app both write it, from
/// different isolates and possibly different processes, so [claim] must be
/// atomic: of any number of concurrent claims for one message, exactly one
/// returns true.
abstract interface class ShownMessageStore {
  /// The newest time among the messages recorded for [community], or null
  /// when none is. Fetches start [shownMessageReorderWindow] before it.
  /// `baseline` is true while that time is a baseline's and no shown message
  /// is as new; a tie with a shown message counts as shown.
  Future<ShownRecordNewest?> newestShown(String community);

  /// Starts the record of [community] at [at], when it has none: the time its
  /// push was set up, so a wake that comes long after has a start for its
  /// fetch. Without one a fetch looks back only [shownMessageReorderWindow]
  /// from the wake, and a message that arrived while the phone was unreachable
  /// longer than that would be missed.
  ///
  /// Does nothing when the community already has a record, so enrolling again
  /// never moves it, unless [restart]: then it records [at] even so, and
  /// keeps every shown message, so a message shown before is still not shown
  /// again. Neither moves [newestShown] backwards.
  Future<void> recordBaseline(
    String community,
    DateTime at, {
    bool restart = false,
  });

  /// Records [eventId] as shown and returns true, unless it is already
  /// recorded or is older than [shownMessageReorderWindow] before the newest
  /// recorded message, in which case it returns false and the caller must not
  /// notify.
  ///
  /// Callers claim before they post, so a message is posted at most once. If
  /// posting then fails, the message is not offered again, which is better
  /// than repeating it. For the same reason, a caller that stops waiting for a
  /// claim must report it as lost (`PushWakeResult.unreported`), even though
  /// the claim may yet return false and cost only a needless fallback.
  Future<bool> claim(String community, String eventId, DateTime createdAt);
}

/// A [ShownMessageStore] kept as two empty marker files per message.
///
/// The claim marker's name holds only the message's own time and id, which
/// never change, so every claim for one message names the same file, and
/// creating it exclusively is atomic across isolates and processes with no
/// lock to take. The claim that creates it wins.
///
/// The winner then writes a watermark marker: the message's time capped at the
/// present, so a future-dated message can't hold back later ones.
/// [newestShown] is the newest watermark, so it needs no shared cursor file
/// whose concurrent read-modify-write could move it backwards. If the process
/// dies between the two files, the fetch only starts earlier, and the claim
/// markers drop what was already shown.
///
/// Markers whose message is older than the reorder window before the newest
/// watermark can never be claimed again, so they are deleted. Retention
/// follows the message's own time, not the capped watermark: a future-dated
/// message still matches the fetch window after its watermark has aged out, so
/// its claim marker must outlive that.
class DirectoryShownMessageStore implements ShownMessageStore {
  DirectoryShownMessageStore(this._root, {DateTime Function()? now})
    : _now = now ?? DateTime.now;

  final Directory _root;
  final DateTime Function() _now;

  Directory _directory(String community) => Directory(
    '${_root.path}/${sha256.convert(community.codeUnits).toString()}',
  );

  static const _maxMarkerSeconds = 999999999999;

  static int _seconds(DateTime time) =>
      (time.millisecondsSinceEpoch ~/ 1000).clamp(0, _maxMarkerSeconds);

  static String _digits(int seconds) => seconds.toString().padLeft(12, '0');

  static final _marker = RegExp(r'^([cw])-([0-9]{12})-([0-9a-f]{64})$');

  /// The community's markers, without a baseline dated after the present.
  ///
  /// A baseline is capped at the phone's clock when it is written, so one
  /// written while the clock ran fast is in the future once the clock is
  /// corrected, and as the newest marker it would hold back every message
  /// until real time caught up. Claim watermarks carry the sender's time, so
  /// only a baseline can be in the future. It is deleted, not only skipped, so
  /// that once real time passes it, it doesn't come back above the claims made
  /// since.
  Future<List<_Marker>> _markers(Directory directory) async {
    if (!await directory.exists()) return const [];
    final markers = <_Marker>[];
    await for (final entry in directory.list()) {
      if (entry is! File) continue;
      final match = _marker.firstMatch(entry.uri.pathSegments.last);
      if (match == null) continue;
      final marker = (
        claim: match.group(1) == 'c',
        seconds: int.parse(match.group(2)!),
        id: match.group(3)!,
        file: entry,
      );
      // Read the clock after listing the file: its writer read the clock
      // before creating it, so a valid baseline is never later than this.
      if (!marker.claim &&
          marker.id == _baselineId &&
          marker.seconds > _seconds(_now())) {
        try {
          await entry.delete();
        } on PathNotFoundException {
          // Another scan deleted it first.
        }
        continue;
      }
      markers.add(marker);
    }
    return markers;
  }

  static int? _newest(Iterable<_Marker> all) {
    final watermarks = [
      for (final marker in all)
        if (!marker.claim) marker.seconds,
    ];
    return watermarks.isEmpty ? null : watermarks.reduce(_max);
  }

  @override
  Future<ShownRecordNewest?> newestShown(String community) async {
    final all = await _markers(_directory(community));
    final newest = _newest(all);
    if (newest == null) return null;
    return (
      at: DateTime.fromMillisecondsSinceEpoch(newest * 1000, isUtc: true),
      baseline: all.every(
        (marker) =>
            marker.claim || marker.seconds < newest || marker.id == _baselineId,
      ),
    );
  }

  /// The baseline's marker names no message, so every baseline names the same
  /// id.
  static final _baselineId = sha256.convert('baseline'.codeUnits).toString();

  @override
  Future<void> recordBaseline(
    String community,
    DateTime at, {
    bool restart = false,
  }) async {
    final directory = _directory(community);
    await directory.create(recursive: true);
    final existing = await _markers(directory);
    if (!restart && _newest(existing) != null) return;
    // A watermark is the whole baseline: it is the newest time, capped at the
    // present like a claim's, and it is pruned like one once messages pass it.
    // Two baselines, or a claim written between the check and here, only add
    // markers, and the newest is their maximum, so none of them loses a record.
    // A restart leaves the claims in place: the next claim prunes those below
    // the new window, which no fetch from it reaches.
    //
    // A restart retires the earlier baselines first, so if the new one is
    // later dropped as future-dated, the record falls back to its claims, or
    // to none, and never to the baseline of an earlier opt-in. Deleting
    // first means a failed write leaves no baseline rather than two.
    if (restart) {
      for (final marker in existing) {
        if (marker.claim || marker.id != _baselineId) continue;
        try {
          await marker.file.delete();
        } on PathNotFoundException {
          // Another scan deleted it first.
        }
      }
    }
    final seconds = _seconds(at);
    final now = _seconds(_now());
    await File(
      '${directory.path}/w-${_digits(seconds < now ? seconds : now)}-$_baselineId',
    ).create();
  }

  @override
  Future<bool> claim(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    if (!RegExp(r'^[0-9a-f]{64}$').hasMatch(eventId)) {
      throw ArgumentError.value(eventId, 'eventId', 'must be 64 hex digits');
    }
    final directory = _directory(community);
    await directory.create(recursive: true);
    final created = _seconds(createdAt);
    try {
      await File(
        '${directory.path}/c-${_digits(created)}-$eventId',
      ).create(exclusive: true);
    } on PathExistsException {
      return false;
    }
    // The claim is won and can't be undone, so nothing after this may throw:
    // a throw would leave a claim that no later wake can win, for a message
    // never shown. If the bookkeeping fails, the message is shown. A missing
    // watermark only makes later fetches start earlier, and a skipped prune
    // runs again on the next claim.
    try {
      final now = _seconds(_now());
      final watermark = created < now ? created : now;
      await File('${directory.path}/w-${_digits(watermark)}-$eventId').create();
      // Check the window only after the markers exist. A concurrent claim that
      // advances the newest watermark may delete markers below its cutoff, and
      // the newest watermark never moves backwards because it is the maximum
      // of marker names and is never itself below a cutoff, so a message that
      // was shown and then pruned is rejected here instead of being claimed
      // again.
      final all = await _markers(directory);
      final cutoff = _newest(all)! - shownMessageReorderWindow.inSeconds;
      for (final marker in all) {
        if (marker.seconds < cutoff) {
          try {
            await marker.file.delete();
          } on PathNotFoundException {
            // Another claim pruned it first.
          }
        }
      }
      return created >= cutoff;
    } on Object {
      return true;
    }
  }
}

int _max(int a, int b) => a > b ? a : b;

typedef _Marker = ({bool claim, int seconds, String id, File file});
