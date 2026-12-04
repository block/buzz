import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/foundation.dart' show debugPrint;

import '../community/community.dart';
import 'push_avatar_cache.dart';

/// Most senders whose avatars one community's wake looks up. The
/// notifications of a busy wake are capped at 20, so most wakes have fewer
/// senders.
const pushWakeMaxAvatars = 8;

/// Where a wake finds the sender avatars the open app saved, which only
/// Android provides.
///
/// A wake never downloads a picture: a notification shows only an avatar the
/// app already saved, and a sender with none gets their letter.
class PushWakeAvatars {
  const PushWakeAvatars({required this.cacheDirectory});

  /// The directory [community]'s avatar cache lives in, or null when the
  /// device has none. It is under the community's own directory, so removing
  /// the community removes it.
  final Future<Directory?> Function(Community community) cacheDirectory;
}

/// The thumbnails saved for [pictures] (sender pubkey to profile `picture`),
/// by sender. It reads only the community's cache on disk.
Future<Map<String, Uint8List>> cachedPushAvatars({
  required Map<String, String> pictures,
  required PushWakeAvatars avatars,
  required Community community,
}) async {
  final found = <String, Uint8List>{};
  final PushAvatarCache cache;
  try {
    final directory = await avatars.cacheDirectory(community);
    if (directory == null) return found;
    cache = PushAvatarCache(directory);
  } on Object catch (error) {
    debugPrint('[PushWakeAvatars] no cache: ${error.runtimeType}');
    return found;
  }
  for (final MapEntry(key: sender, value: picture) in pictures.entries.take(
    pushWakeMaxAvatars,
  )) {
    final key = pushAvatarCacheKey(picture);
    if (key == null) continue;
    final saved = await cache.read(key);
    if (saved != null && saved.length <= pushAvatarMaxThumbnailBytes) {
      found[sender] = saved;
    }
  }
  return found;
}
