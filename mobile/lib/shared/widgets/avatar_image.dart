import 'dart:async';
import 'dart:convert';
import 'dart:ui' as ui;
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart' show ValueListenable;
import 'package:flutter_svg/flutter_svg.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../animated_avatar.dart';
import '../emoji/emoji_avatar.dart';
import '../emoji/native_emoji_glyph.dart';
import '../push/push_avatar_writer.dart';
import '../relay/relay.dart';
import 'avatar_shape.dart';

part 'avatar_image_native.dart';

/// An avatar that supports both remote URLs and inline image data.
///
/// Flutter's [NetworkImage] only loads network URLs, while desktop browsers also
/// accept `data:image/*` sources directly. Agent emoji avatars are inline SVGs,
/// so mobile must decode those before rendering them.
class AvatarImage extends StatelessWidget {
  final String? imageUrl;
  final double radius;
  final Color? backgroundColor;
  final Widget fallback;
  final bool isAgent;

  /// See [AvatarImageContent.fallbackWhileLoading].
  final bool fallbackWhileLoading;

  /// See [AvatarImageContent.notificationSender].
  final String? notificationSender;

  const AvatarImage({
    super.key,
    required this.imageUrl,
    required this.radius,
    required this.fallback,
    this.backgroundColor,
    this.isAgent = false,
    this.fallbackWhileLoading = false,
    this.notificationSender,
  });

  @override
  Widget build(BuildContext context) {
    final animatedAvatar = parseAnimatedAvatarUrl(imageUrl);
    final color = animatedAvatar == null ? backgroundColor : Colors.transparent;
    final content = SizedBox.square(
      dimension: radius * 2,
      child: AvatarImageContent(
        imageUrl: animatedAvatar?.posterUrl ?? imageUrl,
        fallback: fallback,
        preferThumbnail: true,
        fallbackWhileLoading: fallbackWhileLoading,
        // An agent's artwork is not a person's picture.
        notificationSender: isAgent ? null : notificationSender,
      ),
    );
    final clipped = AvatarClip(
      isAgent: isAgent,
      child: isAgent && usesInsetAgentArtwork(imageUrl)
          ? Transform.scale(scale: animatedAvatarArtworkScale, child: content)
          : content,
    );
    // CircleAvatar keeps its theme default when people have no background.
    if (!isAgent) {
      return CircleAvatar(
        radius: radius,
        backgroundColor: color,
        child: clipped,
      );
    }
    return DecoratedBox(
      decoration: ShapeDecoration(
        color: color,
        shape: avatarShape(isAgent: true),
      ),
      child: clipped,
    );
  }
}

/// Image content for avatar surfaces whose shape is supplied by their parent.
class AvatarImageContent extends ConsumerStatefulWidget {
  final String? imageUrl;
  final Widget fallback;
  final BoxFit fit;

  /// Load the relay's small JPEG thumbnail for a small relay-hosted image
  /// (see [MediaImage.preferThumbnail]). People and agent avatars set this,
  /// matching desktop. Leave it off for images that may be transparent: the
  /// thumbnail renders transparent areas black.
  final bool preferThumbnail;

  /// Show [fallback] until a network image's first frame. Off by default:
  /// [Image] resets its frame when its provider changes, so a loaded avatar
  /// would drop to the fallback on every size or picture change instead of
  /// keeping the old picture.
  final bool fallbackWhileLoading;

  /// The pubkey of the person this avatar shows, set where they appear as
  /// someone who may message the user (messages, the inbox, DMs). On Android
  /// the bytes this widget loads are then saved for their notifications (see
  /// [PushAvatarWriter]); the writer never fetches. Null saves nothing.
  final String? notificationSender;

  const AvatarImageContent({
    super.key,
    required this.imageUrl,
    required this.fallback,
    this.fit = BoxFit.cover,
    this.preferThumbnail = false,
    this.fallbackWhileLoading = false,
    this.notificationSender,
  });

  @override
  ConsumerState<AvatarImageContent> createState() => _AvatarImageContentState();
}

class _AvatarImageContentState extends ConsumerState<AvatarImageContent> {
  _AvatarSource? _source;

  @override
  void initState() {
    super.initState();
    _parse();
  }

  @override
  void didUpdateWidget(AvatarImageContent oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (widget.imageUrl != oldWidget.imageUrl) _parse();
  }

  /// A sender's inline image is saved for notifications once parsed, and a
  /// network one once loaded (see [build]).
  void _parse() {
    final source = _source = _AvatarSource.parse(widget.imageUrl);
    final sender = widget.notificationSender;
    if (source is _RasterDataAvatarSource && sender != null) {
      final writer = ref.read(pushAvatarWriterProvider);
      unawaited(
        writer?.save(
          sender: sender,
          picture: widget.imageUrl!,
          image: source.bytes,
        ),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    final centeredFallback = Center(child: widget.fallback);
    final sender = widget.notificationSender;
    final writer = sender == null ? null : ref.watch(pushAvatarWriterProvider);

    return switch (_source) {
      _EmojiAvatarSource(:final emoji, :final color) => ColoredBox(
        color: color,
        child: LayoutBuilder(
          builder: (_, constraints) {
            final glyphSize = constraints.biggest.shortestSide * 258 / 512;
            return Center(
              child: NativeEmojiGlyph(
                emoji: emoji,
                size: glyphSize,
                opticalBoxSize: glyphSize,
              ),
            );
          },
        ),
      ),
      _SvgAvatarSource(:final svg) => SvgPicture.string(
        svg,
        fit: widget.fit,
        placeholderBuilder: (_) => centeredFallback,
        errorBuilder: (_, _, _) => centeredFallback,
      ),
      _RasterDataAvatarSource(:final bytes) => _rasterImage(
        bytes: bytes,
        fallback: centeredFallback,
      ),
      _NetworkAvatarSource(:final url) => MediaImage(
        url: url,
        fit: widget.fit,
        preferThumbnail: widget.preferThumbnail,
        onShownBytesLoaded: writer == null
            ? null
            : (bytes) => unawaited(
                writer.save(sender: sender!, picture: url, image: bytes),
              ),
        frameBuilder: widget.fallbackWhileLoading
            ? (_, child, frame, synchronous) =>
                  synchronous || frame != null ? child : centeredFallback
            : null,
        errorBuilder: (_, _, _) => centeredFallback,
      ),
      null => centeredFallback,
    };
  }

  Widget _rasterImage({required Uint8List bytes, required Widget fallback}) {
    return Image.memory(
      bytes,
      fit: widget.fit,
      errorBuilder: (_, _, _) => fallback,
    );
  }
}

sealed class _AvatarSource {
  const _AvatarSource();

  static _AvatarSource? parse(String? value) {
    final url = value?.trim();
    if (url == null || url.isEmpty) return null;
    if (!url.startsWith('data:image/')) return _NetworkAvatarSource(url);

    try {
      final data = UriData.parse(url);
      if (data.mimeType == 'image/svg+xml') {
        final Uint8List bytes = data.contentAsBytes();
        final svg = utf8.decode(bytes);
        final emojiAvatar = parseEmojiAvatarSvg(svg);
        return emojiAvatar == null
            ? _SvgAvatarSource(svg)
            : _EmojiAvatarSource(
                emojiAvatar.emoji,
                Color(emojiAvatar.colorValue),
              );
      }
      return _RasterDataAvatarSource(data.contentAsBytes());
    } on FormatException {
      return null;
    }
  }
}

class _EmojiAvatarSource extends _AvatarSource {
  final String emoji;
  final Color color;
  const _EmojiAvatarSource(this.emoji, this.color);
}

class _SvgAvatarSource extends _AvatarSource {
  final String svg;
  const _SvgAvatarSource(this.svg);
}

class _RasterDataAvatarSource extends _AvatarSource {
  final Uint8List bytes;
  const _RasterDataAvatarSource(this.bytes);
}

class _NetworkAvatarSource extends _AvatarSource {
  final String url;
  const _NetworkAvatarSource(this.url);
}
