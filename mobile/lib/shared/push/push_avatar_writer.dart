import 'dart:async';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../community/community_provider.dart';
import '../relay/media_disk_cache.dart' show mediaCacheRootProvider;
import '../relay/relay_provider.dart' show pubkeyFromNsec;
import 'push_avatar_cache.dart';

/// Side of a saved notification avatar, in pixels.
const pushAvatarThumbnailSize = 160;

/// Largest image a thumbnail is made from. Avatars the app shows are relay
/// thumbnails or small originals, so a bigger one is skipped, not decoded.
const pushAvatarMaxSourceBytes = 2 * 1024 * 1024;

/// Longest side an image is decoded at for a thumbnail.
const _maxDecodedSide = 4 * pushAvatarThumbnailSize;

/// A circular PNG of [image], [pushAvatarThumbnailSize] pixels across (less
/// when the image is smaller), or null when it does not decode. The image is
/// decoded at the thumbnail's size, never at full size, and the decode,
/// drawing and encode run on the engine's threads, not the UI thread.
Future<Uint8List?> pushAvatarThumbnail(Uint8List image) async {
  if (image.isEmpty || image.length > pushAvatarMaxSourceBytes) return null;
  ui.Codec? codec;
  ui.Image? frame;
  ui.Image? circle;
  ui.Picture? picture;
  try {
    final buffer = await ui.ImmutableBuffer.fromUint8List(image);
    codec = await ui.instantiateImageCodecWithSize(
      buffer,
      // Scaled so the short side is at most the thumbnail's and the long side
      // at most four times that, so a very long image is never decoded whole.
      getTargetSize: (width, height) {
        final shortest = width < height ? width : height;
        final longest = width < height ? height : width;
        var scale = 1.0;
        if (shortest > pushAvatarThumbnailSize) {
          scale = pushAvatarThumbnailSize / shortest;
        }
        if (longest * scale > _maxDecodedSide) {
          scale = _maxDecodedSide / longest;
        }
        if (scale == 1.0) {
          return ui.TargetImageSize(width: width, height: height);
        }
        return ui.TargetImageSize(
          width: (width * scale).round().clamp(1, width),
          height: (height * scale).round().clamp(1, height),
        );
      },
    );
    frame = (await codec.getNextFrame()).image;
    final side = frame.width < frame.height ? frame.width : frame.height;
    if (side <= 0) return null;
    final bounds = ui.Rect.fromLTWH(0, 0, side.toDouble(), side.toDouble());
    final recorder = ui.PictureRecorder();
    ui.Canvas(recorder)
      ..clipPath(ui.Path()..addOval(bounds))
      ..drawImageRect(
        frame,
        ui.Rect.fromLTWH(
          (frame.width - side) / 2,
          (frame.height - side) / 2,
          side.toDouble(),
          side.toDouble(),
        ),
        bounds,
        ui.Paint()..filterQuality = ui.FilterQuality.medium,
      );
    picture = recorder.endRecording();
    circle = await picture.toImage(side, side);
    final png = await circle.toByteData(format: ui.ImageByteFormat.png);
    return png?.buffer.asUint8List(png.offsetInBytes, png.lengthInBytes);
  } catch (error) {
    // Bytes that showed may still fail here; the sender keeps their letter.
    debugPrint('[PushAvatarWriter] thumbnail failed: ${error.runtimeType}');
    return null;
  } finally {
    picture?.dispose();
    circle?.dispose();
    frame?.dispose();
    codec?.dispose();
  }
}

/// Saves the avatars of people the open app shows into the community's
/// [PushAvatarCache], so a later Android wake can put them on notifications
/// without a request of its own.
///
/// It only uses bytes the app already loaded. Saves run one at a time from a
/// bounded queue, with one eviction pass once the queue drains, so a fling
/// through many new avatars costs the UI thread little. Each picture is
/// queued at most once per session, and saved only when its thumbnail is
/// missing or older than [PushAvatarCache.maxAge].
class PushAvatarWriter {
  PushAvatarWriter(this._directory, {this.self});

  /// The community's avatar directory, or null when there is none.
  final Future<Directory?> _directory;

  /// The account's own pubkey, whose avatar never notifies it.
  final String? self;

  /// Most saves waiting at once. A picture dropped for a full queue is not
  /// marked as tried, so its next load queues it again.
  static const maxQueued = 16;

  /// Longest inline (`data:`) picture saved. It is checked before anything
  /// else, so a large one costs a mount only a length check.
  static const maxInlinePicture = 64 * 1024;

  /// The cache keys queued this session. They are at most a short URL or a
  /// small inline picture, so they are kept as they are, not hashed.
  final _tried = <String>{};
  final _queue = <_Save>[];
  Future<void>? _draining;

  /// Queues a thumbnail of [image], the bytes the app showed for [sender]'s
  /// profile [picture]. The future completes once it is saved or skipped, and
  /// never throws.
  Future<void> save({
    required String sender,
    required String picture,
    required Uint8List image,
  }) {
    if (sender.toLowerCase() == self ||
        image.isEmpty ||
        image.length > pushAvatarMaxSourceBytes ||
        (picture.startsWith('data:') && picture.length > maxInlinePicture) ||
        _queue.length >= maxQueued) {
      return Future.value();
    }
    final key = pushAvatarCacheKey(picture);
    if (key == null || !_tried.add(key)) return Future.value();
    final save = _Save(key, image);
    _queue.add(save);
    _draining ??= _drain().whenComplete(() => _draining = null);
    return save.done.future;
  }

  Future<void> _drain() async {
    PushAvatarCache? cache;
    var wrote = false;
    try {
      final directory = await _directory;
      if (directory != null) cache = PushAvatarCache(directory);
    } catch (error) {
      debugPrint('[PushAvatarWriter] no cache: ${error.runtimeType}');
    }
    while (_queue.isNotEmpty) {
      final save = _queue.removeAt(0);
      try {
        if (cache != null && !await cache.isFresh(save.key)) {
          final thumbnail = await pushAvatarThumbnail(save.image);
          if (thumbnail != null) {
            await cache.write(save.key, thumbnail, evict: false);
            wrote = true;
          }
        }
      } catch (error) {
        debugPrint('[PushAvatarWriter] save failed: ${error.runtimeType}');
      }
      // Evict before the batch's last save reports done, so a caller that
      // awaits it sees the cache within its limits.
      if (_queue.isEmpty && wrote) {
        wrote = false;
        await cache!.evict();
      }
      save.done.complete();
    }
  }
}

class _Save {
  _Save(this.key, this.image);
  final String key;
  final Uint8List image;
  final done = Completer<void>();
}

/// The active community's avatar writer on Android, where wakes read the
/// saved avatars; null elsewhere and when there is no community. It uses the
/// directory an Android wake reads for the same community and account.
final pushAvatarWriterProvider = Provider<PushAvatarWriter?>((ref) {
  if (defaultTargetPlatform != TargetPlatform.android) return null;
  final (communityId, signer) = ref.watch(
    activeCommunityProvider.select((value) {
      final community = value.value;
      if (community == null) return (null, null);
      final signer = pubkeyFromNsec(community.nsec?.trim()) ?? community.pubkey;
      return (community.id, signer);
    }),
  );
  if (communityId == null || signer == null) return null;
  final self = signer.toLowerCase();
  return PushAvatarWriter(
    ref
        .watch(mediaCacheRootProvider.future)
        .then(
          (root) => root == null
              ? null
              : PushAvatarCache.directoryFor(root, communityId, self),
        ),
    self: self,
  );
});
