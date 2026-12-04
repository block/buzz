import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:ui' as ui;

import 'package:crypto/crypto.dart';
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
const _maxSourceBytes = 2 * 1024 * 1024;

/// A circular PNG of [image], [pushAvatarThumbnailSize] pixels across (less
/// when the image is smaller), or null when it does not decode. The image is
/// decoded at the thumbnail's size, never at full size, and the decode,
/// drawing and encode run on the engine's threads, not the UI thread.
Future<Uint8List?> pushAvatarThumbnail(Uint8List image) async {
  if (image.isEmpty || image.length > _maxSourceBytes) return null;
  ui.Codec? codec;
  ui.Image? frame;
  ui.Image? circle;
  try {
    final buffer = await ui.ImmutableBuffer.fromUint8List(image);
    codec = await ui.instantiateImageCodecWithSize(
      buffer,
      getTargetSize: (width, height) {
        final shortest = width < height ? width : height;
        if (shortest <= pushAvatarThumbnailSize) {
          return ui.TargetImageSize(width: width, height: height);
        }
        final scale = pushAvatarThumbnailSize / shortest;
        return ui.TargetImageSize(
          width: (width * scale).round(),
          height: (height * scale).round(),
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
    final picture = recorder.endRecording();
    circle = await picture.toImage(side, side);
    picture.dispose();
    final png = await circle.toByteData(format: ui.ImageByteFormat.png);
    return png?.buffer.asUint8List(png.offsetInBytes, png.lengthInBytes);
  } catch (error) {
    // Bytes that showed may still fail here; the sender keeps their letter.
    debugPrint('[PushAvatarWriter] thumbnail failed: ${error.runtimeType}');
    return null;
  } finally {
    circle?.dispose();
    frame?.dispose();
    codec?.dispose();
  }
}

/// Saves the avatars the open app shows into the community's
/// [PushAvatarCache], so a later Android wake can put them on notifications
/// without a request of its own.
///
/// It only uses bytes the app already loaded. Each picture is tried at most
/// once per session, and only when its saved thumbnail is missing or expired.
class PushAvatarWriter {
  PushAvatarWriter(this._directory);

  /// The community's avatar directory, or null when there is none.
  final Future<Directory?> _directory;

  /// Hashes of the pictures this session already tried, so a large `data:`
  /// picture is not kept alive here.
  final _tried = <Digest>{};

  /// Saves the thumbnail of [image], the bytes shown for the profile
  /// [picture]. Never throws.
  Future<void> save(String picture, Uint8List image) async {
    final key = pushAvatarCacheKey(picture);
    if (key == null || !_tried.add(sha256.convert(utf8.encode(key)))) return;
    try {
      final directory = await _directory;
      if (directory == null) return;
      final cache = PushAvatarCache(directory);
      if (await cache.isFresh(key)) return;
      final thumbnail = await pushAvatarThumbnail(image);
      if (thumbnail != null) await cache.write(key, thumbnail);
    } catch (error) {
      debugPrint('[PushAvatarWriter] save failed: ${error.runtimeType}');
    }
  }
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
  return PushAvatarWriter(
    ref
        .watch(mediaCacheRootProvider.future)
        .then(
          (root) => root == null
              ? null
              : PushAvatarCache.directoryFor(
                  root,
                  communityId,
                  signer.toLowerCase(),
                ),
        ),
  );
});
