import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:crypto/crypto.dart';
import 'package:flutter/foundation.dart' show debugPrint;
import 'package:path/path.dart' as p;
import 'package:uuid/uuid.dart';

import '../relay/media_disk_cache.dart' show MediaDiskCache;

/// Most bytes one cached avatar may have. A thumbnail over this is not kept,
/// so the cache can't be filled by a few oversized files.
const pushAvatarMaxThumbnailBytes = 256 * 1024;

/// Bounded files of the sender avatars an Android wake has already fetched,
/// so a later notification from the same sender shows it without a request.
///
/// It holds the finished thumbnails (small PNGs), one file per picture source,
/// named by a hash of the source. A cache belongs to one community and
/// account: [directory] is under the community's directory in the app's
/// caches, so removing the community deletes it (see
/// `MediaDiskCache.removeOrphans`).
///
/// Several isolates or processes may use one directory (a wake and the
/// foreground app's cleanup), so a save publishes its file with a rename, and
/// nothing is kept in memory. A file is as old as the save that wrote it:
/// [maxAge] expires it, so a picture served from a URL that changes in place
/// is fetched again, and [maxFiles] and [maxBytes] evict the oldest saves.
class PushAvatarCache {
  PushAvatarCache(
    this.directory, {
    this.maxFiles = defaultMaxFiles,
    this.maxBytes = defaultMaxBytes,
    this.maxAge = defaultMaxAge,
    DateTime Function()? now,
  }) : _now = now ?? DateTime.now;

  static const defaultMaxFiles = 64;
  static const defaultMaxBytes = 4 * 1024 * 1024;
  static const defaultMaxAge = Duration(days: 7);

  /// A save that left its part file behind, because the process ended
  /// mid-write, is removed once it is this old.
  static const _abandonedPartAge = Duration(minutes: 1);

  /// Where [communityId]'s avatars for the account [signer] live under the
  /// caches [root]: inside the community's own directory, so removing the
  /// community, or its removal being swept after a failure, deletes them. Each
  /// account has its own, so one account's pictures never serve another's.
  static Directory directoryFor(
    Directory root,
    String communityId,
    String signer,
  ) => Directory(
    p.join(
      MediaDiskCache.communityDirectory(root, communityId).path,
      'push-avatars',
      signer,
    ),
  );

  final Directory directory;
  final int maxFiles;
  final int maxBytes;
  final Duration maxAge;
  final DateTime Function() _now;

  File _file(String source) => File(
    p.join(directory.path, '${sha256.convert(utf8.encode(source))}.png'),
  );

  /// The thumbnail saved for [source], or null when there is none or it has
  /// expired.
  Future<Uint8List?> read(String source) async {
    final file = _file(source);
    try {
      final modified = await file.lastModified();
      if (_now().difference(modified) > maxAge) {
        await file.delete();
        return null;
      }
      final bytes = await file.readAsBytes();
      return bytes.isEmpty ? null : bytes;
    } on FileSystemException {
      // Not saved, or removed by an eviction or the community's removal since.
      return null;
    }
  }

  /// Saves [thumbnail] for [source], then evicts the oldest saves past the
  /// limits. A save that fails costs only a later request, so it is logged,
  /// never thrown.
  Future<void> write(String source, Uint8List thumbnail) async {
    if (thumbnail.isEmpty || thumbnail.length > pushAvatarMaxThumbnailBytes) {
      return;
    }
    try {
      await directory.create(recursive: true);
      final target = _file(source);
      // A name of its own, so concurrent saves never write one file.
      final part = File('${target.path}.${const Uuid().v4()}.part');
      await part.writeAsBytes(thumbnail, flush: true);
      await part.rename(target.path);
      await _evict();
    } on FileSystemException catch (error) {
      debugPrint('[PushAvatarCache] save failed: ${error.runtimeType}');
    }
  }

  Future<void> _evict() async {
    final saves = <({File file, DateTime modified, int length})>[];
    await for (final entry in directory.list(followLinks: false)) {
      if (entry is! File) continue;
      try {
        final stat = await entry.stat();
        if (entry.path.endsWith('.part')) {
          if (_now().difference(stat.modified) > _abandonedPartAge) {
            await entry.delete();
          }
        } else {
          saves.add((file: entry, modified: stat.modified, length: stat.size));
        }
      } on FileSystemException {
        // Removed by another writer since the listing.
      }
    }
    saves.sort((a, b) => b.modified.compareTo(a.modified));
    var total = 0;
    var count = 0;
    for (final save in saves) {
      count++;
      total += save.length;
      if (count <= maxFiles && total <= maxBytes) continue;
      try {
        await save.file.delete();
      } on FileSystemException {
        // Removed by another writer since the listing.
      }
    }
  }
}
