import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:path_provider/path_provider.dart';

/// How far before the newest shown message a message may be and still be
/// shown. Wakes can be handled out of order, and the relay accepts a
/// `created_at` up to 15 minutes off, so a new message can carry an earlier
/// time than one already shown. Anything older is history. This is the same
/// window the iOS notification cache uses (`presentationReorderWindow`).
const shownMessageReorderWindow = Duration(minutes: 15);

/// The record of messages already shown in a notification, or seen in the
/// app, so later wakes don't notify for them again.
///
/// The background wake handler and the foreground app both write it, from
/// different isolates and possibly different processes, so [claim] must be
/// atomic: of any number of concurrent claims for one message, exactly one
/// returns true, and none does once [recordShown] has recorded it.
abstract interface class ShownMessageStore {
  /// The newest time among the messages recorded for [community], or null
  /// when none is. Fetches start [shownMessageReorderWindow] before it.
  Future<DateTime?> newestShown(String community);

  /// Records [eventId] as shown and returns true, unless it is already
  /// recorded or is older than [shownMessageReorderWindow] before the newest
  /// recorded message, in which case it returns false and the caller must not
  /// notify.
  ///
  /// Either way the caller fetched the message, so [newestShown] moves up to
  /// its time (capped at the present). A claim lost to [recordShown] still
  /// advances the next fetch past what the app already received.
  ///
  /// Callers claim before they post, so a message is posted at most once. If
  /// posting then fails, the message is not offered again, which is better
  /// than repeating it. For the same reason, a caller that stops waiting for a
  /// claim must report it as lost (`PushWakeResult.unreported`), even though
  /// the claim may yet return false and cost only a needless fallback.
  Future<bool> claim(String community, String eventId, DateTime createdAt);

  /// Records [eventId] as shown, so no later [claim] for it wins, and touches
  /// nothing else. The app calls it for each message it receives live, which
  /// says nothing about the messages before it, so unlike [claim] it never
  /// moves [newestShown]: a wake still fetches what the app never received.
  Future<void> recordShown(
    String community,
    String eventId,
    DateTime createdAt,
  );
}

/// Opens the shown-message record that the app and background wakes share.
Future<ShownMessageStore> openShownMessageStore() async {
  final support = await getApplicationSupportDirectory();
  return DirectoryShownMessageStore(
    Directory('${support.path}/shown_messages'),
  );
}

/// A [ShownMessageStore] kept as empty marker files: a claim marker per
/// message, and a watermark marker per message a wake fetched.
///
/// The claim marker's name holds only the message's own time and id, which
/// never change, so every claim for one message names the same file, and
/// creating it exclusively is atomic across isolates and processes with no
/// lock to take. The claim that creates it wins. [recordShown] creates only
/// this marker.
///
/// A wake that claims the message then writes a watermark marker, whether it
/// won or lost to [recordShown]: the message's time capped at the present, so a
/// future-dated message can't hold back later ones. A lost claim writes it
/// exclusively and stops if it is already there, so repeated wakes over
/// recorded messages don't rescan the directory.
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

  /// Each community's directory, created once for [recordShown], which the
  /// app calls on its UI isolate for every message it receives.
  final _created = <String, Future<Directory>>{};

  static const _maxMarkerSeconds = 999999999999;

  static int _seconds(DateTime time) =>
      (time.millisecondsSinceEpoch ~/ 1000).clamp(0, _maxMarkerSeconds);

  static String _digits(int seconds) => seconds.toString().padLeft(12, '0');

  static final _marker = RegExp(r'^([cw])-([0-9]{12})-([0-9a-f]{64})$');

  static final _eventId = RegExp(r'^[0-9a-f]{64}$');

  static void _checkEventId(String eventId) {
    if (!_eventId.hasMatch(eventId)) {
      throw ArgumentError.value(eventId, 'eventId', 'must be 64 hex digits');
    }
  }

  static File _claimMarker(Directory directory, int created, String eventId) =>
      File('${directory.path}/c-${_digits(created)}-$eventId');

  Future<List<({bool claim, int seconds, File file})>> _markers(
    Directory directory,
  ) async {
    if (!await directory.exists()) return const [];
    return [
      await for (final entry in directory.list())
        if (entry is File)
          if (_marker.firstMatch(entry.uri.pathSegments.last) case final match?)
            (
              claim: match.group(1) == 'c',
              seconds: int.parse(match.group(2)!),
              file: entry,
            ),
    ];
  }

  static int? _newest(Iterable<({bool claim, int seconds, File file})> all) {
    final watermarks = [
      for (final marker in all)
        if (!marker.claim) marker.seconds,
    ];
    return watermarks.isEmpty ? null : watermarks.reduce(_max);
  }

  @override
  Future<DateTime?> newestShown(String community) async {
    final newest = _newest(await _markers(_directory(community)));
    if (newest == null) return null;
    return DateTime.fromMillisecondsSinceEpoch(newest * 1000, isUtc: true);
  }

  @override
  Future<bool> claim(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    _checkEventId(eventId);
    final directory = _directory(community);
    await directory.create(recursive: true);
    final created = _seconds(createdAt);
    try {
      await _claimMarker(directory, created, eventId).create(exclusive: true);
    } on PathExistsException {
      // Lost, usually to the app, which records each message it receives
      // without a watermark. This wake fetched the message, so its watermark
      // still advances the next fetch: otherwise a wake that reaches only
      // messages the app already recorded would fetch them all again on every
      // wake. A watermark already there means another wake did this.
      try {
        await _advance(directory, created, eventId, exclusive: true);
      } on Object {
        // Bookkeeping only. The next lost or won claim tries again.
      }
      return false;
    }
    // The claim is won and can't be undone, so nothing after this may throw:
    // a throw would leave a claim that no later wake can win, for a message
    // never shown. If the bookkeeping fails, the message is shown. A missing
    // watermark only makes later fetches start earlier, and a skipped prune
    // runs again on the next claim.
    try {
      return created >= await _advance(directory, created, eventId);
    } on Object {
      return true;
    }
  }

  /// Writes the watermark for a message a wake fetched, prunes the markers
  /// below the reorder window and returns its cutoff. When [exclusive], an
  /// existing watermark throws [PathExistsException] before the scan.
  Future<int> _advance(
    Directory directory,
    int created,
    String eventId, {
    bool exclusive = false,
  }) async {
    final now = _seconds(_now());
    final watermark = created < now ? created : now;
    await File(
      '${directory.path}/w-${_digits(watermark)}-$eventId',
    ).create(exclusive: exclusive);
    // Check the window only after the markers exist. A concurrent claim that
    // advances the newest watermark may delete markers below its cutoff, and
    // the newest watermark never moves backwards because it is the maximum of
    // marker names and is never itself below a cutoff, so a message that was
    // shown and then pruned is rejected here instead of being claimed again.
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
    return cutoff;
  }

  @override
  Future<void> recordShown(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    _checkEventId(eventId);
    final creating = _created[community] ??= _directory(
      community,
    ).create(recursive: true);
    final Directory directory;
    try {
      directory = await creating;
    } on Object {
      // The next message tries again.
      if (identical(_created[community], creating)) _created.remove(community);
      rethrow;
    }
    try {
      await _claimMarker(
        directory,
        _seconds(createdAt),
        eventId,
      ).create(exclusive: true);
    } on PathExistsException {
      // A wake claimed it first.
    }
  }
}

int _max(int a, int b) => a > b ? a : b;
