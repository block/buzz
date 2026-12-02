import 'dart:io';

import 'package:crypto/crypto.dart';
import 'package:flutter/foundation.dart';
import 'package:path_provider/path_provider.dart';

/// How far before the newest shown message a message may be and still be
/// shown. Wakes can be handled out of order, and the relay accepts a
/// `created_at` up to 15 minutes off, so a new message can carry an earlier
/// time than one already shown. Anything older is history. This is the same
/// window the iOS notification cache uses (`presentationReorderWindow`).
const shownMessageReorderWindow = Duration(minutes: 15);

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
/// app, so later wakes don't notify for them again.
///
/// The background wake handler and the foreground app both write it, from
/// different isolates and possibly different processes, so [claim] must be
/// atomic: of any number of concurrent claims for one message, exactly one
/// returns true, and none does once [recordShown] has recorded it.
abstract interface class ShownMessageStore {
  /// The newest time among the messages recorded for [community], or null
  /// when none is. Fetches start [shownMessageReorderWindow] before it.
  ///
  /// `baseline` is true while that time is a baseline's and no shown message
  /// is as new; a tie with a shown message counts as shown.
  ///
  /// Every wake calls it first, so it may also do a bounded amount of
  /// cleanup.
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
  /// Either way the caller fetched the message, so the first claim for it
  /// moves [newestShown] up to its time, capped at the present then. A claim
  /// lost to [recordShown] still advances the next fetch past what the app
  /// already received, and a later claim for the same message moves nothing.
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

/// A [ShownMessageStore] kept as empty marker files:
///
/// - `c-<time>-<id>`, the claim marker. Its name holds only the message's own
///   time and id, which never change, so every claim for one message names
///   the same file, and creating it exclusively is atomic across isolates and
///   processes with no lock to take. The claim that creates it wins.
///   [recordShown] creates only this marker.
/// - `w-<time>-<id>`, the watermark, kept in the `w` subdirectory so a won
///   claim can read the newest one without listing every claim marker the
///   app recorded during a long foreground session. It is written by the
///   first wake to claim the message, whether it won or lost to
///   [recordShown]: the message's time capped at the present, so a
///   future-dated message can't hold back later ones. Uncapped, its name is
///   derived from the message alone, so a later lost claim stops at it with
///   one exclusive create.
/// - `a-<time>-<id>`, written only when the watermark was capped, whose name
///   then depends on the clock: a wake has accounted for this message. A
///   later lost claim stops at it, so a future-dated message moves the
///   watermark once.
///
/// Stores written before the `w` subdirectory keep their watermarks beside
/// the claim markers. [newestShown] reads both, and a won claim takes the
/// newest it read as a floor, so those still count until newer ones replace
/// them. A claim with no [newestShown] before it lists both too. Those
/// stores wrote no accounting marker, so a lost claim for a message with one
/// of their watermarks writes nothing.
///
/// No lost claim lists the directory, and an uncapped one at or below the
/// newest watermark this store last read for the community touches nothing
/// after its failed create: its watermark could not raise the newest.
/// [newestShown] is the newest watermark, so it needs no shared cursor file
/// whose concurrent read-modify-write could move it backwards. If the process
/// dies between the files, a community with an earlier watermark only fetches
/// from earlier: the next wake accounts for the message, and the claim markers
/// drop what was already shown. One with none yet fetches from the clock, as
/// it would had the claim marker been the only file written.
///
/// Markers whose time is older than the reorder window before the newest
/// watermark are deleted by [newestShown], which every wake calls first,
/// watermarks first, and by won claims, which after a [newestShown] see only
/// watermarks. Together they try at most [maxPrunedPerWake] for each community
/// between one [newestShown] and the next. Retention
/// follows the time in each name. For the claim and accounting markers that
/// is the message's own time, not the capped watermark: a future-dated
/// message still matches the fetch window after its watermark has aged out,
/// so they must outlive that.
class DirectoryShownMessageStore implements ShownMessageStore {
  DirectoryShownMessageStore(this._root, {DateTime Function()? now})
    : _now = now ?? DateTime.now;

  final Directory _root;
  final DateTime Function() _now;

  Directory _directory(String community) => Directory(
    '${_root.path}/${sha256.convert(community.codeUnits).toString()}',
  );

  static Directory _watermarks(Directory directory) =>
      Directory('${directory.path}/w');

  /// Each community's directory, created once for [recordShown], which the
  /// app calls on its UI isolate for every message it receives.
  final _created = <String, Future<Directory>>{};

  /// The newest message watermark [newestShown] last read for each community,
  /// never a baseline, which may later be retired or dropped as future-dated.
  /// A lost claim for an uncapped message at or below it can't raise the
  /// newest message watermark, so it writes nothing more, and a won claim's
  /// window and prune start no earlier than it. The newest message watermark
  /// on disk is never pruned, so it can only be at or above this. A community is a key here, with no value when
  /// there was no watermark, from its first [newestShown] on: only then has
  /// this store read any watermark kept beside the claim markers.
  final _floor = <String, int?>{};

  /// The messages with a watermark beside the claim markers, from an older
  /// store, when [newestShown] last read each community. That store wrote no
  /// accounting marker for a capped watermark, so a lost claim for one of
  /// these writes nothing: its watermark is already there.
  final _beside = <String, Set<String>>{};

  static const _maxMarkerSeconds = 999999999999;

  /// The most stale markers a wake tries to delete for one community, between
  /// its [newestShown] and its won claims, so a directory the app filled
  /// during a long foreground session can't hold up the fetch that follows.
  /// The rest wait for later wakes. Won claims list only watermarks, so what
  /// the app recorded doesn't slow them either.
  static const maxPrunedPerWake = 256;

  /// What is left of each community's [maxPrunedPerWake], reset by
  /// [newestShown].
  final _pruneBudget = <String, int>{};

  /// The most claim markers [recordShown] keeps for one community. Only a
  /// wake prunes by age, and Android drops every wake while notifications are
  /// off, so the app's records need a bound of their own. A message beyond it
  /// may notify again, as it would with no record.
  static const maxRecorded = 2048;

  /// How many records [recordShown] made for each community since its last
  /// [trimRecorded]. The first record trims, then every [maxPrunedPerWake]th.
  final _sinceTrim = <String, int>{};

  /// Each community's last [trimRecorded], so the next one lists only after
  /// it, and two trims in a burst don't delete the same markers.
  final _trimming = <String, Future<void>>{};

  static int _seconds(DateTime time) =>
      (time.millisecondsSinceEpoch ~/ 1000).clamp(0, _maxMarkerSeconds);

  static String _digits(int seconds) => seconds.toString().padLeft(12, '0');

  static final _marker = RegExp(r'^([caw])-([0-9]{12})-([0-9a-f]{64})$');

  static final _eventId = RegExp(r'^[0-9a-f]{64}$');

  static void _checkEventId(String eventId) {
    if (!_eventId.hasMatch(eventId)) {
      throw ArgumentError.value(eventId, 'eventId', 'must be 64 hex digits');
    }
  }

  static File _file(Directory directory, String kind, int seconds, String id) =>
      File('${directory.path}/$kind-${_digits(seconds)}-$id');

  /// The markers of [directory], without a baseline dated after the present.
  ///
  /// A baseline is capped at the phone's clock when it is written, so one
  /// written while the clock ran fast is in the future once the clock is
  /// corrected, and as the newest watermark it would hold back every message
  /// until real time caught up. Message watermarks are capped at the present
  /// when written too, but only a baseline is deleted here: it names no
  /// message, so dropping it loses no record. It is deleted, not only skipped,
  /// so that once real time passes it, it doesn't come back above the claims
  /// made since.
  Future<List<_Marker>> _markers(Directory directory) async {
    if (!await directory.exists()) return const [];
    final markers = <_Marker>[];
    await for (final entry in directory.list()) {
      if (entry is! File) continue;
      final match = _marker.firstMatch(entry.uri.pathSegments.last);
      if (match == null) continue;
      final marker = (
        kind: match.group(1)!,
        seconds: int.parse(match.group(2)!),
        id: match.group(3)!,
        file: entry,
      );
      // Read the clock after listing the file: its writer read the clock
      // before creating it, so a valid baseline is never later than this.
      if (_isBaseline(marker) && marker.seconds > _seconds(_now())) {
        await _delete(entry);
        continue;
      }
      markers.add(marker);
    }
    return markers;
  }

  /// The baseline's marker names no message, so every baseline names the same
  /// id.
  static final _baselineId = sha256.convert('baseline'.codeUnits).toString();

  static bool _isBaseline(_Marker marker) =>
      marker.kind == 'w' && marker.id == _baselineId;

  static int? _newest(Iterable<_Marker> all) {
    final watermarks = [
      for (final marker in all)
        if (marker.kind == 'w') marker.seconds,
    ];
    return watermarks.isEmpty ? null : watermarks.reduce(_max);
  }

  /// The newest watermark of a message, leaving out the baseline. Only this
  /// drives pruning: a baseline written with the clock ahead is later dropped
  /// as future-dated, and if it had pruned, the records of messages shown
  /// just before it would be gone with it.
  static int? _newestMessage(Iterable<_Marker> all) =>
      _newest(all.where((marker) => !_isBaseline(marker)));

  static Future<void> _delete(File file) async {
    try {
      await file.delete();
    } on Object {
      // Pruned first by another claim, or undeletable. Bookkeeping only: the
      // next prune tries again, and one stuck file holds up no other.
    }
  }

  /// Deletes markers of [all] older than [cutoff], as many as is left of
  /// [community]'s budget. Failed deletes count too, so a directory where
  /// deletes fail is still bounded.
  Future<void> _prune(
    String community,
    Iterable<_Marker> all,
    int cutoff,
  ) async {
    for (final marker in all) {
      final left = _pruneBudget[community] ?? maxPrunedPerWake;
      if (left <= 0) return;
      if (marker.seconds < cutoff) {
        _pruneBudget[community] = left - 1;
        await _delete(marker.file);
      }
    }
  }

  /// The watermarks of [directory], and with [everything] also the markers
  /// beside them, where older stores kept their watermarks too. Those are
  /// listed first: a concurrent wake may delete one after writing a newer
  /// watermark into the subdirectory, which this listing then still sees.
  Future<List<_Marker>> _listed(
    Directory directory, {
    required bool everything,
  }) async {
    final beside = everything ? await _markers(directory) : const [];
    return [...await _markers(_watermarks(directory)), ...beside];
  }

  @override
  Future<ShownRecordNewest?> newestShown(String community) async {
    final directory = _directory(community);
    final all = await _listed(directory, everything: true);
    _beside[community] = {
      for (final marker in all)
        if (marker.kind == 'w' && marker.file.parent.path == directory.path)
          marker.file.uri.pathSegments.last.substring(15),
    };
    final newest = _newest(all);
    final newestMessage = _newestMessage(all);
    _floor[community] = newestMessage;
    _pruneBudget[community] = maxPrunedPerWake;
    if (newest == null) return null;
    // Every wake starts here, so a wake whose claims all lose, which never
    // lists the directory, still cleans up. The deletes are bounded so a
    // directory the app filled can't hold up the fetch that follows. Stale
    // watermarks go first, since they are all a won claim lists. A baseline
    // bounds the fetch but prunes nothing.
    if (newestMessage != null) {
      await _prune(
        community,
        all,
        newestMessage - shownMessageReorderWindow.inSeconds,
      );
    }
    return (
      at: DateTime.fromMillisecondsSinceEpoch(newest * 1000, isUtc: true),
      baseline: all.every(
        (marker) =>
            marker.kind != 'w' ||
            marker.seconds < newest ||
            marker.id == _baselineId,
      ),
    );
  }

  @override
  Future<void> recordBaseline(
    String community,
    DateTime at, {
    bool restart = false,
  }) async {
    final directory = _directory(community);
    await _watermarks(directory).create(recursive: true);
    final existing = await _listed(directory, everything: true);
    if (!restart && _newest(existing) != null) return;
    // A watermark is the whole baseline: it is the newest time, capped at the
    // present like a claim's, and it is pruned like one once messages pass it.
    // Two baselines, or a claim written between the check and here, only add
    // watermarks, and the newest is their maximum, so none of them loses a
    // record. A restart leaves the claims in place: they are pruned once a
    // message's watermark passes them, never by a baseline.
    //
    // A restart retires the earlier baselines first, so if the new one is
    // later dropped as future-dated, the record falls back to its claims, or
    // to none, and never to the baseline of an earlier opt-in. Deleting
    // first means a failed write leaves no baseline rather than two.
    //
    // Unlike a prune, this delete must succeed, so a failure reaches Settings,
    // which reports it and lets the user retry.
    if (restart) {
      for (final marker in existing) {
        if (!_isBaseline(marker)) continue;
        try {
          await marker.file.delete();
        } on PathNotFoundException {
          // Retired by a concurrent restart.
        }
      }
    }
    final seconds = _seconds(at);
    final now = _seconds(_now());
    await _file(
      _watermarks(directory),
      'w',
      seconds < now ? seconds : now,
      _baselineId,
    ).create();
  }

  @override
  Future<bool> claim(
    String community,
    String eventId,
    DateTime createdAt,
  ) async {
    _checkEventId(eventId);
    final directory = _directory(community);
    final watermarks = _watermarks(directory);
    await watermarks.create(recursive: true);
    final created = _seconds(createdAt);
    final now = _seconds(_now());
    final capped = created > now;
    final watermark = _file(watermarks, 'w', capped ? now : created, eventId);
    final accounted = _file(directory, 'a', created, eventId);
    try {
      await _file(directory, 'c', created, eventId).create(exclusive: true);
    } on PathExistsException {
      // Lost, usually to the app, which records each message it receives
      // without a watermark, or to an earlier wake. This wake fetched the
      // message, so the first wake to account for it advances the next fetch:
      // otherwise a wake that reaches only messages the app already recorded
      // would fetch them all again on every wake. Later claims stop at the
      // first one's record, so a future-dated message can't move the
      // watermark again as the clock advances. Nothing here lists the
      // directory; stale markers wait for [newestShown] or a won claim.
      final floor = _floor[community];
      // At or below the newest watermark, the first claim's watermark could
      // not raise it, so it doesn't matter whether there is one.
      if (!capped && floor != null && created <= floor) return false;
      if (_beside[community]?.contains(eventId) ?? false) return false;
      try {
        if (capped) {
          await accounted.create(exclusive: true);
        } else if (await accounted.exists()) {
          // First accounted for while it was still ahead of the clock.
          return false;
        }
        await watermark.create(exclusive: !capped);
      } on Object {
        // Bookkeeping only. A missing watermark makes the fetch start earlier.
      }
      return false;
    }
    // The claim is won and can't be undone, so nothing after this may throw:
    // a throw would leave a claim that no later wake can win, for a message
    // never shown. If the bookkeeping fails, the message is shown. A missing
    // watermark only makes later fetches start earlier, and a skipped or
    // partial prune continues on the next claim or wake.
    try {
      // Before the watermark, so a crash between them leaves no watermark a
      // later claim could add a second one to.
      if (capped) await accounted.create();
      await watermark.create();
      // Check the window only after the markers exist. A concurrent claim that
      // advances the newest watermark may delete markers below its cutoff, and
      // the newest watermark never moves backwards because it is the maximum
      // of marker names and is never itself below a cutoff, so a message that
      // was shown and then pruned is rejected here instead of being claimed
      // again. After a [newestShown], only the watermarks are listed, with
      // the newest it read as a floor for any an older store kept beside the
      // claim markers.
      final floor = _floor[community];
      final all = await _listed(
        directory,
        everything: !_floor.containsKey(community),
      );
      final window = shownMessageReorderWindow.inSeconds;
      final cutoff = _max(_newest(all) ?? 0, floor ?? 0) - window;
      // This claim just wrote its own watermark, so there is always a newest
      // message here, and a baseline never sets what is pruned.
      final pruneBelow = _max(_newestMessage(all) ?? 0, floor ?? 0) - window;
      await _prune(community, all, pruneBelow);
      return created >= cutoff;
    } on Object {
      return true;
    }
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
      await _file(
        directory,
        'c',
        _seconds(createdAt),
        eventId,
      ).create(exclusive: true);
    } on PathExistsException {
      // A wake claimed it first.
    }
    final since = _sinceTrim[community];
    if (since != null && since < maxPrunedPerWake - 1) {
      _sinceTrim[community] = since + 1;
      return;
    }
    _sinceTrim[community] = 0;
    final previous = _trimming[community] ?? Future<void>.value();
    final trimming = _trimming[community] = previous
        .catchError((Object _) {})
        .then((_) => trimRecorded(community));
    await trimming;
  }

  /// Deletes the oldest claim markers of [community] beyond the newest
  /// [maxRecorded], at most [maxPrunedPerWake] at a time, and touches no
  /// watermark or accounting marker. Deleting a claim marker can only let a
  /// later claim win, and a won claim still checks its window, so this is
  /// safe while a wake runs.
  @visibleForTesting
  Future<void> trimRecorded(String community) async {
    final claims = [
      for (final marker in await _markers(_directory(community)))
        if (marker.kind == 'c') marker,
    ]..sort((a, b) => a.seconds.compareTo(b.seconds));
    final excess = claims.length - maxRecorded;
    for (final marker in claims.take(excess.clamp(0, maxPrunedPerWake))) {
      await _delete(marker.file);
    }
  }
}

int _max(int a, int b) => a > b ? a : b;

typedef _Marker = ({String kind, int seconds, String id, File file});
