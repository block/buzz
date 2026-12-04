import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/foundation.dart' show debugPrint;
import 'package:http/http.dart' as http;

import '../community/community.dart';
import '../community/community_storage.dart';
import '../relay/media_auth.dart';
import '../relay/media_image.dart' show relayThumbnailUrls;
import '../relay/relay_provider.dart' show RelayConfig, pubkeyFromNsec;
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

/// Most senders whose avatars one community's wake looks up, and later
/// fetches. The notifications of a busy wake are capped at 20, so most wakes
/// have fewer senders.
const pushWakeMaxAvatars = 8;

/// Makes a bounded, circular PNG of an image's bytes, or null when they are not
/// an image it can decode. This is the one native step: Android decodes and
/// downsamples images in its platform code, bounded by sampling before any
/// pixels are decoded, while Dart would have to decode in full, and an engine
/// with no UI has no dependable image encoder.
typedef PushAvatarThumbnailer = Future<Uint8List?> Function(Uint8List image);

/// What a wake needs to show sender avatars, which only Android provides:
/// where a community keeps its avatar cache and how to make a thumbnail.
///
/// A notification shows only an avatar already in the cache, so a picture
/// never holds a notification up. A sender whose picture isn't cached gets
/// their letter, and the picture is fetched after the notifications are
/// posted ([cachePushAvatars]), so their later notifications show it.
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

/// The key [source] is cached under: the URL without its fragment, or the
/// whole `data:` picture.
String _cacheKey(PushAvatarSource source, String picture) => switch (source) {
  PushAvatarUrl(:final url) => url.toString(),
  PushAvatarData() => picture.trim(),
};

/// A sender avatar a wake found no cached thumbnail for, to fetch after the
/// notifications it would have shown are posted.
class PushAvatarFetch {
  const PushAvatarFetch({
    required this.community,
    required this.source,
    required this.cacheKey,
    required this.relayHeaders,
    required this.eventIds,
  });

  final Community community;
  final PushAvatarSource source;
  final String cacheKey;

  /// The headers the community's relay requests carry, as the wake read them.
  final Map<String, String> relayHeaders;

  /// The notifications this sender's avatar is for. A fetch is kept only while
  /// one of them is still returned.
  final Set<String> eventIds;

  /// One fetch per picture and community, however many senders share it.
  String get id => '${community.id}\n$cacheKey';
}

/// The thumbnails [cachedPushAvatars] found, by sender, and the fetches for
/// the senders it found none for.
typedef CachedPushAvatars = ({
  Map<String, Uint8List> found,
  List<PushAvatarFetch> misses,
});

/// The cached thumbnails for [pictures] (sender pubkey to profile `picture`),
/// by sender, and a fetch for each sender with none. It reads only the
/// community's cache on disk, never the network: a notification shows only an
/// avatar that is ready. [eventIds] says which notifications each sender's
/// avatar is for. A community with no cache directory gets neither, since
/// nothing fetched for it could be kept.
Future<CachedPushAvatars> cachedPushAvatars({
  required Map<String, String> pictures,
  required Map<String, Set<String>> eventIds,
  required PushWakeAvatars avatars,
  required Community community,
  required Map<String, String> relayHeaders,
}) async {
  final found = <String, Uint8List>{};
  final misses = <PushAvatarFetch>[];
  final PushAvatarCache cache;
  try {
    final directory = await avatars.cacheDirectory(community);
    if (directory == null) return (found: found, misses: misses);
    cache = PushAvatarCache(directory);
  } on Object catch (error) {
    debugPrint('[PushWakeAvatars] no cache: ${error.runtimeType}');
    return (found: found, misses: misses);
  }
  for (final MapEntry(key: sender, value: picture) in pictures.entries.take(
    pushWakeMaxAvatars,
  )) {
    // A `data:` picture is its own key, so a cached one is found without
    // decoding it: only a picture that was valid was ever saved.
    final trimmed = picture.trim();
    final inline = trimmed.startsWith('data:');
    final url = inline ? null : parsePushAvatarSource(trimmed);
    if (!inline && url == null) continue;
    final key = url == null ? trimmed : _cacheKey(url, trimmed);
    final saved = await cache.read(key);
    if (saved != null && saved.length <= pushAvatarMaxThumbnailBytes) {
      found[sender] = saved;
      continue;
    }
    final source = url ?? parsePushAvatarSource(trimmed);
    if (source == null) continue;
    if (!await cache.recentlyMissed(key)) {
      misses.add(
        PushAvatarFetch(
          community: community,
          source: source,
          cacheKey: key,
          relayHeaders: relayHeaders,
          eventIds: eventIds[sender] ?? const {},
        ),
      );
    }
  }
  return (found: found, misses: misses);
}

/// Whether [url] is on [base]'s origin: the same scheme, host and port,
/// counting a default port the same whether or not it is written.
bool _sameOrigin(Uri url, Uri base) {
  String host(Uri uri) {
    final host = uri.host.toLowerCase();
    return host.endsWith('.') ? host.substring(0, host.length - 1) : host;
  }

  return url.scheme.toLowerCase() == base.scheme.toLowerCase() &&
      host(url) == host(base) &&
      url.port == base.port;
}

/// Fetches [fetches] into their communities' caches, so later notifications
/// from those senders show their avatars. It runs after the notifications are
/// posted and never changes them.
///
/// Everything ends with [budget] or [cancel], whatever the network does:
/// downloads still running are aborted, and a picture that arrives later is
/// neither decoded nor saved. Each picture is fetched once, however many
/// senders share it. A picture that can't be fetched or decoded, or that is
/// still loading when [budget] ends, is recorded as missed, and wakes skip it
/// for [PushAvatarCache.missAge]; one stopped by [cancel] is not, since a new
/// wake cut it short.
///
/// A picture hosted on its community's relay (`/media/` on the relay's own
/// origin: scheme, host and port) is read as the app reads it: the relay's
/// thumbnail first, the original when the relay has none, with the media read
/// signature and the headers the relay's other requests carry. Those
/// credentials go only to that origin, and a request carrying them never
/// follows a redirect. A picture on any other host is fetched with no
/// credentials.
///
/// A community removed while its pictures were being fetched must not get its
/// cache back: once the saves are done, [loadCommunities] is read again, and a
/// community no longer there loses its avatar directory.
Future<void> cachePushAvatars({
  required List<PushAvatarFetch> fetches,
  required PushWakeAvatars avatars,
  required http.Client client,
  required Duration budget,
  Future<void>? cancel,
  Future<List<Community>> Function()? loadCommunities,
}) async {
  final stop = Completer<void>();
  void halt() {
    if (!stop.isCompleted) stop.complete();
  }

  final timer = Timer(budget, halt);
  var cancelled = false;
  unawaited(
    cancel?.then((_) {
      cancelled = true;
      halt();
    }),
  );
  final saves = <Future<void>>[];
  final saved = <String, Community>{};
  final settled = <String>{};

  /// Runs [save] on [fetch]'s cache. It is tracked from the moment it is
  /// called, so the removal check below always comes after it.
  Future<void> store(
    PushAvatarFetch fetch,
    Future<void> Function(PushAvatarCache cache) save,
  ) {
    Future<void> run() async {
      try {
        final directory = await avatars.cacheDirectory(fetch.community);
        if (directory == null) return;
        saved[fetch.community.id] = fetch.community;
        await save(PushAvatarCache(directory));
      } on Object catch (error) {
        debugPrint('[PushWakeAvatars] not saved: ${error.runtimeType}');
      }
    }

    final saving = run();
    saves.add(saving);
    return saving;
  }

  Future<Uint8List?> download(
    Uri url, {
    required MediaGetAuthService? mediaAuth,
    required Map<String, String> relayHeaders,
  }) async {
    final candidates = mediaAuth != null
        ? [...relayThumbnailUrls(url.toString(), mediaAuth), url.toString()]
        : [url.toString()];
    for (final candidate in candidates) {
      final response = await boundedGet(
        client,
        Uri.parse(candidate),
        maxBytes: pushAvatarMaxDownloadBytes,
        headers: mediaAuth != null
            ? {...mediaAuth.headersFor(candidate), ...relayHeaders}
            : const {},
        followRedirects: mediaAuth == null,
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

  /// The media read signature for a picture on [community]'s relay, or null
  /// when the picture is anywhere else and gets no credentials.
  MediaGetAuthService? relayMediaAuth(Community community, Uri url) {
    final nsec = community.nsec?.trim();
    if (nsec == null || nsec.isEmpty) return null;
    // Invites store the relay's wss:// URL; its media is on the http origin.
    final base = Uri.parse(
      RelayConfig(baseUrl: community.relayUrl, nsec: nsec).baseUrl,
    );
    if (!_sameOrigin(url, base) || !url.path.startsWith('/media/')) {
      return null;
    }
    return MediaGetAuthService(
      baseUrl: base.toString(),
      nsec: nsec,
      pubkey: (community.pubkey ?? pubkeyFromNsec(nsec))?.toLowerCase(),
    );
  }

  Future<void> load(PushAvatarFetch fetch) async {
    Uint8List? thumbnail;
    try {
      final Uint8List? image;
      switch (fetch.source) {
        case PushAvatarData(:final bytes):
          image = bytes;
        case PushAvatarUrl(:final url):
          image = await download(
            url,
            mediaAuth: relayMediaAuth(fetch.community, url),
            relayHeaders: fetch.relayHeaders,
          );
      }
      // A picture that arrives too late is dropped before it costs the
      // native decoder anything.
      if (stop.isCompleted) return;
      if (image != null) thumbnail = await avatars.thumbnail(image);
    } on Object catch (error) {
      // No picture, a failed download or an undecodable image leave the
      // sender's letter, as before.
      debugPrint('[PushWakeAvatars] no avatar: ${error.runtimeType}');
    }
    if (stop.isCompleted) return;
    settled.add(fetch.id);
    final usable =
        thumbnail != null &&
        thumbnail.isNotEmpty &&
        thumbnail.length <= pushAvatarMaxThumbnailBytes;
    await store(
      fetch,
      (cache) => usable
          ? cache.write(fetch.cacheKey, thumbnail!)
          : cache.writeMiss(fetch.cacheKey),
    );
  }

  try {
    final unique = <String, PushAvatarFetch>{};
    final perCommunity = <String, int>{};
    for (final fetch in fetches) {
      if (unique.containsKey(fetch.id)) continue;
      final count = perCommunity[fetch.community.id] ?? 0;
      if (count >= pushWakeMaxAvatars) continue;
      perCommunity[fetch.community.id] = count + 1;
      unique[fetch.id] = fetch;
    }
    await Future.any([
      Future.wait([for (final fetch in unique.values) load(fetch)]),
      stop.future,
    ]);
    timer.cancel();
    // Aborts whatever is still running, so a request that outlived the budget
    // does not keep downloading, and nothing more is saved.
    halt();
    // A picture slower than the whole budget would be as slow on the next
    // wake, so it waits out a miss too.
    if (!cancelled) {
      for (final fetch in unique.values) {
        if (!settled.contains(fetch.id)) {
          unawaited(store(fetch, (cache) => cache.writeMiss(fetch.cacheKey)));
        }
      }
    }
  } finally {
    timer.cancel();
    halt();
  }
  // Saves already started finish (they are local and short) before the
  // community list is read, so none can land after the check.
  await Future.wait(saves);
  if (saved.isEmpty) return;
  try {
    final stored = {
      for (final community
          in await (loadCommunities ?? CommunityStorage().loadAll)())
        community.id,
    };
    for (final community in saved.values) {
      if (stored.contains(community.id)) continue;
      final directory = await avatars.cacheDirectory(community);
      if (directory == null) continue;
      if (await directory.exists()) await directory.delete(recursive: true);
      // The save recreated the directories above it too (the cache's own and
      // the community's), which are removed when nothing else is in them.
      var parent = directory.parent;
      for (var level = 0; level < 2; level++, parent = parent.parent) {
        try {
          await parent.delete();
        } on FileSystemException {
          break;
        }
      }
    }
  } on Object catch (error) {
    // The launch sweep removes a removed community's caches.
    debugPrint('[PushWakeAvatars] removal check failed: ${error.runtimeType}');
  }
}
