import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/foundation.dart' show debugPrint;
import 'package:http/http.dart' as http;

import '../community/community.dart';
import '../relay/media_auth.dart';
import '../relay/media_image.dart' show relayThumbnailUrls;
import '../utils/bounded_fetch.dart';
import 'push_avatar_cache.dart';

/// Most bytes of an avatar a wake downloads or decodes, as iOS's notification
/// extension does. A larger one is not an avatar worth waiting for.
const pushAvatarMaxDownloadBytes = 2 * 1024 * 1024;

/// Longest a picture URL may be.
const _maxSourceLength = 2048;

/// Longest a `data:` picture may be: base64 of [pushAvatarMaxDownloadBytes]
/// plus its header.
const _maxDataSourceLength = pushAvatarMaxDownloadBytes * 4 ~/ 3 + 128;

/// Most senders whose avatars one community's wake looks up. The notifications
/// of a busy wake are capped at 20, so most wakes have fewer senders.
const pushWakeMaxAvatars = 8;

/// Makes a bounded, circular PNG of an image's bytes, or null when they are not
/// an image it can decode. This is the one native step: Android decodes and
/// downsamples images in its platform code, bounded by sampling before any
/// pixels are decoded, while Dart would have to decode in full, and an engine
/// with no UI has no dependable image encoder.
typedef PushAvatarThumbnailer = Future<Uint8List?> Function(Uint8List image);

/// What a wake needs to show sender avatars, which only Android provides:
/// where a community keeps its avatar cache and how to make a thumbnail.
class PushWakeAvatars {
  const PushWakeAvatars({
    required this.cacheDirectory,
    required this.thumbnail,
  });

  /// The directory [community]'s avatar cache lives in, or null when the
  /// device has none, so nothing is saved. It must be under the community's
  /// own directory, so removing the community removes it.
  final Future<Directory?> Function(Community community) cacheDirectory;
  final PushAvatarThumbnailer thumbnail;
}

/// Where a profile's `picture` is read from, or null when it is not one a wake
/// fetches: a `data:` image (PNG, JPEG or WebP, base64) or an http(s) URL with
/// no credentials, as on iOS. SVG pictures are skipped, since Android has no
/// bounded decoder for them.
sealed class PushAvatarSource {
  const PushAvatarSource();
}

class PushAvatarUrl extends PushAvatarSource {
  const PushAvatarUrl(this.url);

  /// The URL without its fragment: an animated avatar's fragment names the
  /// still frame to use, which is the URL itself.
  final Uri url;
}

class PushAvatarData extends PushAvatarSource {
  const PushAvatarData(this.bytes);
  final Uint8List bytes;
}

PushAvatarSource? parsePushAvatarSource(String picture) {
  final trimmed = picture.trim();
  if (trimmed.startsWith('data:')) {
    if (trimmed.length > _maxDataSourceLength) return null;
    final comma = trimmed.indexOf(',');
    if (comma < 0) return null;
    const allowed = {
      'data:image/png;base64',
      'data:image/jpeg;base64',
      'data:image/webp;base64',
    };
    if (!allowed.contains(trimmed.substring(0, comma).toLowerCase())) {
      return null;
    }
    try {
      final bytes = base64.decode(trimmed.substring(comma + 1));
      return bytes.isEmpty || bytes.length > pushAvatarMaxDownloadBytes
          ? null
          : PushAvatarData(bytes);
    } on FormatException {
      return null;
    }
  }
  if (trimmed.isEmpty || trimmed.length > _maxSourceLength) return null;
  final uri = Uri.tryParse(trimmed);
  if (uri == null ||
      uri.host.isEmpty ||
      uri.userInfo.isNotEmpty ||
      (uri.scheme != 'http' && uri.scheme != 'https')) {
    return null;
  }
  return PushAvatarUrl(uri.removeFragment());
}

/// Thumbnails for [pictures] (sender pubkey to profile `picture`), by sender.
///
/// Every sender's lookup ends with [budget], whatever the network does: what
/// is not ready by then is left out, and the notification shows its letter. The
/// map it returns is a snapshot: a download still running afterwards is
/// aborted and its result dropped, so an avatar never arrives after the
/// notification it was for. A picture that can't be fetched or decoded is the
/// same as a sender with none: the avatar is a presentation detail, so its
/// failure never hides a message that is already recorded as shown.
///
/// A picture hosted on [community]'s relay (`/media/` on its own origin, and
/// the same scheme) is read as the app reads it: the relay's thumbnail first,
/// the original when the relay has none, with the media read signature and the
/// [relayHeaders] the relay's other requests carry. Those credentials go only
/// to that origin, and a request carrying them never follows a redirect. A
/// picture on any other host is fetched with no credentials.
Future<Map<String, Uint8List>> loadPushAvatars({
  required Map<String, String> pictures,
  required PushWakeAvatars avatars,
  required Community community,
  required MediaGetAuthService mediaAuth,
  required Map<String, String> relayHeaders,
  required http.Client client,
  required Duration budget,
}) async {
  final found = <String, Uint8List>{};
  final stop = Completer<void>();
  final timer = Timer(budget, () {
    if (!stop.isCompleted) stop.complete();
  });
  final relayScheme = Uri.tryParse(community.relayUrl)?.scheme;
  late final cache = avatars
      .cacheDirectory(community)
      .then(
        (directory) => directory == null ? null : PushAvatarCache(directory),
        onError: (Object _) => null,
      );

  Future<Uint8List?> download(Uri url, {required bool relayMedia}) async {
    final candidates = relayMedia
        ? [...relayThumbnailUrls(url.toString(), mediaAuth), url.toString()]
        : [url.toString()];
    for (final candidate in candidates) {
      final response = await boundedGet(
        client,
        Uri.parse(candidate),
        maxBytes: pushAvatarMaxDownloadBytes,
        headers: relayMedia
            ? {...mediaAuth.headersFor(candidate), ...relayHeaders}
            : const {},
        followRedirects: !relayMedia,
        stallTimeout: budget,
        maxFetchDuration: budget,
        cancel: stop.future,
      );
      if (response.statusCode == 200) return response.bytes;
      // Older relays, and media uploaded before WebP thumbnails, have only
      // the JPEG one, and externally populated media may have neither.
      if (response.statusCode != 404) return null;
    }
    return null;
  }

  Future<void> load(String sender, PushAvatarSource source) async {
    try {
      final Uint8List? thumbnail;
      switch (source) {
        case PushAvatarData(:final bytes):
          thumbnail = await avatars.thumbnail(bytes);
        case PushAvatarUrl(:final url):
          final key = url.toString();
          final saved = await (await cache)?.read(key);
          if (saved != null) {
            thumbnail = saved;
            break;
          }
          final relayMedia =
              url.scheme == relayScheme &&
              mediaAuth.isRelayMediaUrl(url.toString());
          final image = await download(url, relayMedia: relayMedia);
          // A picture that arrives after the budget is dropped before it costs
          // the native decoder anything.
          if (image == null || stop.isCompleted) return;
          thumbnail = await avatars.thumbnail(image);
          if (thumbnail != null && !stop.isCompleted) {
            await (await cache)?.write(key, thumbnail);
          }
      }
      if (thumbnail == null ||
          thumbnail.isEmpty ||
          thumbnail.length > pushAvatarMaxThumbnailBytes) {
        return;
      }
      found[sender] = thumbnail;
    } on Object catch (error) {
      // No picture, a failed download or an undecodable image leave the
      // sender's letter, which is the notification without an avatar.
      debugPrint('[PushWakeAvatars] no avatar: ${error.runtimeType}');
    }
  }

  try {
    final loads = <Future<void>>[];
    for (final MapEntry(key: sender, value: picture) in pictures.entries.take(
      pushWakeMaxAvatars,
    )) {
      final source = parsePushAvatarSource(picture);
      if (source != null) loads.add(load(sender, source));
    }
    await Future.any([Future.wait(loads), stop.future]);
    return Map.of(found);
  } finally {
    timer.cancel();
    // Aborts whatever is still running, so a request that outlived the budget
    // does not keep downloading.
    if (!stop.isCompleted) stop.complete();
  }
}
