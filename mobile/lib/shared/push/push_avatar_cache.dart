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

/// Longest a picture URL may be.
const _maxSourceLength = 2048;

/// Longest a `data:` picture whose avatar is kept may be, so neither the app
/// nor a wake hashes a larger key.
const pushAvatarMaxDataPicture = 64 * 1024;

/// The key a profile `picture` is cached under, or null when it is not one
/// whose avatar is kept: an http(s) URL with no credentials, without its
/// fragment (an animated avatar's fragment names its still frame, which is the
/// URL itself), or a PNG, JPEG or WebP `data:` image, whole. The app saving a
/// thumbnail and a wake reading one both use it, so they find the same file.
String? pushAvatarCacheKey(String picture) {
  final trimmed = picture.trim();
  if (trimmed.startsWith('data:')) {
    if (trimmed.length > pushAvatarMaxDataPicture) return null;
    final comma = trimmed.indexOf(',');
    if (comma < 0) return null;
    const allowed = {
      'data:image/png;base64',
      'data:image/jpeg;base64',
      'data:image/webp;base64',
    };
    return allowed.contains(trimmed.substring(0, comma).toLowerCase())
        ? trimmed
        : null;
  }
  if (trimmed.isEmpty || trimmed.length > _maxSourceLength) return null;
  final uri = Uri.tryParse(trimmed);
  if (uri == null ||
      uri.host.isEmpty ||
      uri.userInfo.isNotEmpty ||
      (uri.scheme != 'http' && uri.scheme != 'https')) {
    return null;
  }
  return uri.removeFragment().toString();
}

/// Bounded files of the sender avatars the open app has shown, so an Android
/// wake can show them in notifications without a request.
///
/// It holds the finished thumbnails (small PNGs), one file per picture source,
/// named by a hash of the source. A cache belongs to one community and
/// account: [directory] is under the community's directory in the app's
/// caches, so removing the community deletes it (see
/// `MediaDiskCache.removeOrphans`).
///
/// Several isolates or processes may use one directory (the app saving and a
/// wake reading), so a save publishes its file with a rename, and nothing is
/// kept in memory. A file's modified time is when it was saved: after [maxAge]
/// the app saves it again when it shows the picture ([isFresh]), so a picture
/// served from a URL that changes in place is refreshed, but a wake still
/// shows the older file until then. Its access time is when the app last
/// showed it, and [maxFiles] and [maxBytes] evict the least recently shown.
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

  String _name(String source) => '${sha256.convert(utf8.encode(source))}';
  File _file(String source) =>
      File(p.join(directory.path, '${_name(source)}.png'));

  /// The thumbnail saved for [source], however old, or null when there is
  /// none.
  Future<Uint8List?> read(String source) async {
    try {
      final bytes = await _file(source).readAsBytes();
      return bytes.isEmpty ? null : bytes;
    } on FileSystemException {
      // Not saved, or removed by an eviction or the community's removal since.
      return null;
    }
  }

  /// Whether [source] has a thumbnail saved within [maxAge]. One that has is
  /// marked as shown now, so eviction keeps it over pictures shown less
  /// recently.
  Future<bool> isFresh(String source) async {
    final file = _file(source);
    try {
      final modified = await file.lastModified();
      if (_now().difference(modified) > maxAge) return false;
      await file.setLastAccessed(_now());
      return true;
    } on FileSystemException {
      return false;
    }
  }

  /// Saves [thumbnail] for [source], then, with [evict], evicts the least
  /// recently shown saves past the limits. A save that fails costs only that
  /// sender's picture, so it is logged, never thrown.
  Future<void> write(
    String source,
    Uint8List thumbnail, {
    bool evict = true,
  }) async {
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
      if (evict) await this.evict();
    } on FileSystemException catch (error) {
      debugPrint('[PushAvatarCache] save failed: ${error.runtimeType}');
    }
  }

  /// Deletes the least recently shown saves past [maxFiles] and [maxBytes],
  /// and part files a save abandoned. Never throws.
  Future<void> evict() async {
    try {
      await _evict();
    } on FileSystemException catch (error) {
      debugPrint('[PushAvatarCache] eviction failed: ${error.runtimeType}');
    }
  }

  Future<void> _evict() async {
    final saves = <({File file, DateTime shown, int length})>[];
    await for (final entry in directory.list(followLinks: false)) {
      if (entry is! File) continue;
      try {
        final stat = await entry.stat();
        if (entry.path.endsWith('.part')) {
          if (_now().difference(stat.modified) > _abandonedPartAge) {
            await entry.delete();
          }
        } else {
          // A save counts as shown when it is written.
          final shown = stat.accessed.isAfter(stat.modified)
              ? stat.accessed
              : stat.modified;
          saves.add((file: entry, shown: shown, length: stat.size));
        }
      } on FileSystemException {
        // Removed by another writer since the listing.
      }
    }
    saves.sort((a, b) => b.shown.compareTo(a.shown));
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
