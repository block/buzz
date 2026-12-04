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
/// when the image is smaller), or null when it does not decode. A still image
/// is decoded at the thumbnail's size, never at full size. An animated one
/// (GIF, animated WebP, APNG) always decodes its frames at full size, so one
/// larger than a still image's decode size is skipped, and any frame is drawn
/// down to the thumbnail's size. The decode, drawing and encode run on the
/// engine's threads, not the UI thread.
Future<Uint8List?> pushAvatarThumbnail(Uint8List image) async {
  if (image.isEmpty || image.length > pushAvatarMaxSourceBytes) return null;
  ui.Codec? codec;
  ui.Image? frame;
  ui.Image? circle;
  ui.Picture? picture;
  var intrinsicLongest = 0;
  try {
    final buffer = await ui.ImmutableBuffer.fromUint8List(image);
    codec = await ui.instantiateImageCodecWithSize(
      buffer,
      // Scaled so the short side is at most the thumbnail's and the long side
      // at most four times that, so a very long image is never decoded whole.
      getTargetSize: (width, height) {
        intrinsicLongest = width < height ? height : width;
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
    // Multi-frame codecs ignore the target size.
    if (codec.frameCount > 1 && intrinsicLongest > _maxDecodedSide) {
      return null;
    }
    frame = (await codec.getNextFrame()).image;
    final side = frame.width < frame.height ? frame.width : frame.height;
    if (side <= 0) return null;
    final size = side < pushAvatarThumbnailSize
        ? side
        : pushAvatarThumbnailSize;
    final bounds = ui.Rect.fromLTWH(0, 0, size.toDouble(), size.toDouble());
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
    circle = await picture.toImage(size, size);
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
/// bounded queue. The cache is scanned for eviction with the session's first
/// write (so files a process left before its idle pass don't build up), after
/// every [evictEvery] writes, and once saves have been idle for [idleEviction],
/// all inside the one serial drain, so the directory holds at most
/// [PushAvatarCache.maxFiles] plus [evictEvery] files and a fling through new
/// avatars doesn't scan it per row. Each picture is queued at most once per
/// session, and written only when its thumbnail is missing or older than
/// [PushAvatarCache.maxAge].
class PushAvatarWriter {
  PushAvatarWriter(
    this._directory, {
    this.self,
    PushAvatarCache Function(Directory directory)? cache,
    this.idleEviction = defaultIdleEviction,
  }) : _cacheFor = cache ?? PushAvatarCache.new;

  /// The community's avatar directory, or null when there is none.
  final Future<Directory?> _directory;
  final PushAvatarCache Function(Directory directory) _cacheFor;

  /// The account's own pubkey, whose avatar never notifies it.
  final String? self;

  /// Most saves waiting at once. A picture dropped for a full queue is not
  /// marked as tried, so a later load of it this session queues it again; an
  /// image the app already decoded doesn't load again, so that may be the
  /// next session.
  static const maxQueued = 16;

  /// Longest picture saved, checked before anything else, so a large inline
  /// (`data:`) one costs a mount only a length check. A URL is far shorter.
  static const maxInlinePicture = pushAvatarMaxDataPicture;

  /// Writes between eviction passes.
  static const evictEvery = 8;

  /// How long saves must pause before an eviction pass covers the writes
  /// since the last one.
  final Duration idleEviction;
  static const defaultIdleEviction = Duration(seconds: 1);

  /// The cache keys queued this session. They are at most a short URL or a
  /// small inline picture, so they are kept as they are, not hashed.
  final _tried = <String>{};
  final _queue = <_Save>[];
  Future<void>? _draining;
  PushAvatarCache? _cache;
  bool _opened = false;
  bool _wroteThisSession = false;
  int _sinceEviction = 0;
  bool _evictionDue = false;
  Timer? _idle;
  bool _disposed = false;

  /// Queues a thumbnail of [image], the bytes the app showed for [sender]'s
  /// profile [picture]. The future completes once it is saved or skipped, and
  /// never throws.
  Future<void> save({
    required String sender,
    required String picture,
    required Uint8List image,
  }) {
    if (_disposed ||
        picture.length > maxInlinePicture ||
        sender.toLowerCase() == self ||
        image.isEmpty ||
        image.length > pushAvatarMaxSourceBytes ||
        _queue.length >= maxQueued) {
      return Future.value();
    }
    final key = pushAvatarCacheKey(picture);
    if (key == null || !_tried.add(key)) return Future.value();
    final save = _Save(key, image);
    _queue.add(save);
    _armIdle();
    _startDrain();
    return save.done.future;
  }

  /// Runs the eviction pass the idle timer would, now, once queued saves are
  /// done, and leaves no timer pending.
  @visibleForTesting
  Future<void> flush() async {
    await _draining;
    _idle?.cancel();
    _idle = null;
    if (_disposed || _sinceEviction == 0) return;
    _evictionDue = true;
    _startDrain();
    await _draining;
  }

  /// Stops saving, and cancels the idle eviction.
  void dispose() {
    _disposed = true;
    _idle?.cancel();
    _idle = null;
  }

  /// Starts (or restarts) the idle eviction.
  void _armIdle() {
    _idle?.cancel();
    _idle = Timer(idleEviction, () {
      _idle = null;
      if (_disposed || _sinceEviction == 0) return;
      _evictionDue = true;
      _startDrain();
    });
  }

  void _startDrain() {
    _draining ??= _drain().whenComplete(() => _draining = null);
  }

  Future<void> _evict() async {
    _sinceEviction = 0;
    _evictionDue = false;
    await _cache?.evict();
  }

  Future<void> _drain() async {
    if (!_opened) {
      _opened = true;
      try {
        final directory = await _directory;
        if (directory != null) _cache = _cacheFor(directory);
      } catch (error) {
        debugPrint('[PushAvatarWriter] no cache: ${error.runtimeType}');
      }
    }
    final cache = _cache;
    while (_queue.isNotEmpty || _evictionDue) {
      if (_disposed) {
        // Queued saves are dropped, but their futures still complete.
        for (final save in _queue) {
          save.done.complete();
        }
        _queue.clear();
        _evictionDue = false;
        return;
      }
      if (_queue.isEmpty) {
        await _evict();
        continue;
      }
      final save = _queue.removeAt(0);
      try {
        if (cache != null && !await cache.isFresh(save.key)) {
          final thumbnail = await pushAvatarThumbnail(save.image);
          if (thumbnail != null) {
            await cache.write(save.key, thumbnail, evict: false);
            _sinceEviction++;
            if (!_wroteThisSession || _sinceEviction >= evictEvery) {
              _wroteThisSession = true;
              await _evict();
            }
          }
        }
      } catch (error) {
        debugPrint('[PushAvatarWriter] save failed: ${error.runtimeType}');
      } finally {
        save.done.complete();
      }
    }
    // A write the drain finished after the last save's timer fired still
    // gets its idle eviction.
    if (!_disposed && _sinceEviction > 0 && _idle == null) _armIdle();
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
  final writer = PushAvatarWriter(
    ref
        .watch(mediaCacheRootProvider.future)
        .then(
          (root) => root == null
              ? null
              : PushAvatarCache.directoryFor(root, communityId, self),
        ),
    self: self,
  );
  ref.onDispose(writer.dispose);
  return writer;
});
