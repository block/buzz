import 'dart:math' as math;

import 'package:flutter/foundation.dart';

import '../../../shared/deeplink/deep_link.dart';
import '../../../shared/mentions/mention_bindings.dart';
import '../../../shared/mentions/mention_identity_links.dart';
import '../message_media.dart';
import 'buzz_link_label.dart';
import 'channel_token_pattern.dart';
import 'link_normalizer.dart';
import 'markdown_escapes.dart';

/// One piece of a message preview: plain text or an inline token that renders
/// as a chip or image.
@immutable
sealed class PreviewPiece {
  const PreviewPiece();
}

/// Inline emphasis a [PreviewText] keeps when links are kept.
enum PreviewEmphasis { bold, italic, strikethrough, underline }

final class PreviewText extends PreviewPiece {
  final String text;
  final PreviewEmphasis? emphasis;
  const PreviewText(this.text, [this.emphasis]);

  @override
  bool operator ==(Object other) =>
      other is PreviewText && other.text == text && other.emphasis == emphasis;
  @override
  int get hashCode => Object.hash(text, emphasis);
  @override
  String toString() =>
      emphasis == null ? 'PreviewText($text)' : 'PreviewText($text, $emphasis)';
}

final class PreviewMention extends PreviewPiece {
  final String pubkey;
  final String label;

  /// The full label, before shortening a pubkey qualifier.
  final String semanticsLabel;
  const PreviewMention({
    required this.pubkey,
    required this.label,
    required this.semanticsLabel,
  });

  @override
  bool operator ==(Object other) =>
      other is PreviewMention &&
      other.pubkey == pubkey &&
      other.label == label &&
      other.semanticsLabel == semanticsLabel;
  @override
  int get hashCode => Object.hash(pubkey, label, semanticsLabel);
  @override
  String toString() => 'PreviewMention($pubkey, $label)';
}

final class PreviewEmoji extends PreviewPiece {
  final String shortcode;
  final String url;
  const PreviewEmoji({required this.shortcode, required this.url});

  @override
  bool operator ==(Object other) =>
      other is PreviewEmoji && other.shortcode == shortcode && other.url == url;
  @override
  int get hashCode => Object.hash(shortcode, url);
  @override
  String toString() => 'PreviewEmoji($shortcode)';
}

final class PreviewChannel extends PreviewPiece {
  final String name;
  const PreviewChannel(this.name);

  @override
  bool operator ==(Object other) =>
      other is PreviewChannel && other.name == name;
  @override
  int get hashCode => name.hashCode;
  @override
  String toString() => 'PreviewChannel($name)';
}

/// A link drawn as its [label], kept only when [messagePreviewPieces] is
/// asked for links.
final class PreviewLink extends PreviewPiece {
  final String label;
  final String url;
  const PreviewLink(this.label, this.url);

  @override
  bool operator ==(Object other) =>
      other is PreviewLink && other.label == label && other.url == url;
  @override
  int get hashCode => Object.hash(label, url);
  @override
  String toString() => 'PreviewLink($label, $url)';
}

final class PreviewMedia extends PreviewPiece {
  final MessageMediaKind kind;
  const PreviewMedia(this.kind);

  @override
  bool operator ==(Object other) => other is PreviewMedia && other.kind == kind;
  @override
  int get hashCode => kind.hashCode;
  @override
  String toString() => 'PreviewMedia(${kind.name})';
}

/// The pieces of a [maxLines] preview of Markdown [content], without parsing
/// it as Markdown.
///
/// Block syntax is dropped line by line and inline emphasis is unwrapped, the
/// way desktop's `getMarkdownPreviewText` does, so the cost is linear in the
/// part of the message that can show. Each kept source line starts a new
/// line, so lines past the first `maxLines + 1` are never read; the extra one
/// keeps the overflow that ends the preview with an ellipsis. Inline code is
/// kept as literal text.
///
/// [mentionBindings] and [channelNames] are keyed by lowercase name,
/// [customEmoji] maps a lowercase shortcode to its image URL, and
/// [imetaByUrl] is keyed by normalized URL. With [links], links other than
/// embeds and identity links are [PreviewLink]s instead of their label's text,
/// and outermost emphasis keeps its [PreviewEmphasis].
List<PreviewPiece> messagePreviewPieces(
  String content, {
  required int maxLines,
  Map<String, Set<String>> mentionBindings = const {},
  Map<String, String> mentionNames = const {},
  Map<String, String> mentionLabels = const {},
  Map<String, String> customEmoji = const {},
  Map<String, String> channelNames = const {},
  Map<String, ImetaEntry> imetaByUrl = const {},
  bool links = false,
}) {
  final builder = _PreviewBuilder(
    links: links,
    mentionBindings: mentionBindings,
    mentionNames: mentionNames,
    mentionLabels: mentionLabels,
    customEmoji: customEmoji,
    channelNames: channelNames,
    imetaByUrl: imetaByUrl,
  );
  var first = true;
  for (final line in _keptLines(content, maxLines)) {
    if (!first) builder.text('\n');
    first = false;
    if (line.code) {
      builder.text(line.text);
    } else {
      builder.line(line.text);
    }
  }
  return builder.pieces;
}

/// The leading part of [content] that [messagePreviewPieces] reads for a
/// [maxLines] preview, so whole-message preprocessing such as link
/// normalization and mention binding can run on just that part.
String messagePreviewSource(String content, {required int maxLines}) {
  var end = 0;
  for (final line in _keptLines(content, maxLines)) {
    end = line.end;
  }
  return content.substring(0, end);
}

/// The keys of the identity links a [maxLines] preview of [content] draws,
/// read as the preview reads them (outside code, within its source limit),
/// so a row resolves and loads only names it shows. The preview reads one
/// line past [maxLines] to know it overflows; that line is never drawn.
Set<String> messagePreviewIdentityKeys(
  String content, {
  required int maxLines,
}) => maxLines > 0 && content.contains('nostr:npub1')
    ? {
        for (final piece in messagePreviewPieces(
          normalizeBareLinks(
            messagePreviewSource(content, maxLines: maxLines - 1),
          ),
          maxLines: maxLines - 1,
        ))
          if (piece is PreviewMention) piece.pubkey,
      }
    : const {};

/// The first `maxLines + 1` lines that render, trimmed and without block
/// syntax, read lazily so the rest of [content] is never scanned. Lines that
/// don't render still cost a scan, so reading also stops after
/// [_maxScanLength] characters. [code] marks a line inside a fenced block, and
/// [end] is its end offset in [content].
Iterable<({String text, bool code, int end})> _keptLines(
  String content,
  int maxLines,
) sync* {
  var kept = 0;
  // The open fence's run (for example ``` or ~~~~), or null outside one.
  String? fence;
  var fenceQuoted = false;
  var inQuote = false;
  var start = 0;
  while (start <= content.length &&
      start <= _maxScanLength &&
      kept <= maxLines) {
    // A long line wraps past the visible lines well before this length, so
    // reading stops there rather than at the line's real end.
    var cap = math.min(content.length, start + 2 * _maxLineLength);
    if (cap < content.length && _isHighSurrogate(content.codeUnitAt(cap - 1))) {
      cap--;
    }
    var end = start;
    while (end < cap && content.codeUnitAt(end) != _newline) {
      end++;
    }
    final cut = end == cap && cap < content.length;
    var line = content.substring(start, end).trim();
    start = cut ? content.length + 1 : end + 1;
    // A backtick or tilde fence opens at a line starting with three or more
    // of its character and closes only at a line holding nothing else but at
    // least as many, as the full message reads it. Outside an unquoted fence,
    // a quote marker enters a blockquote and only a blank line leaves it,
    // closing a fence opened inside it. That quoted fence closes at a closer
    // with or without the marker; an unquoted fence closes only at an
    // unmarked closer, and markers and blank lines inside it are code.
    if (line.isEmpty) {
      if (fence == null || fenceQuoted) {
        inQuote = false;
        fence = null;
      }
      continue;
    }
    final unquoted = line.replaceFirst(_quote, '').trim();
    if (fence == null) {
      if (unquoted != line) inQuote = true;
      if (_fenceRun.firstMatch(unquoted) case final open?) {
        fence = open[1];
        fenceQuoted = inQuote;
        continue;
      }
    } else {
      final closer = fenceQuoted ? unquoted : line;
      if (closer.startsWith(fence) &&
          closer.split('').every((c) => c == fence![0])) {
        fence = null;
        continue;
      }
    }
    final fenceOpen = fence != null;
    if (fenceOpen && fenceQuoted) line = unquoted;
    if (line.isEmpty) continue;
    if (!fenceOpen) {
      if (_rule.hasMatch(line) || _tableDivider.hasMatch(line)) continue;
      line = _blockPrefix(line);
      if (line.isEmpty) continue;
    }
    if (line.length > _maxLineLength) {
      line = line.substring(0, _maxLineLength);
    }
    kept++;
    yield (text: line, code: fenceOpen, end: end);
  }
}

const _maxLineLength = 2000;
const _maxScanLength = 8 * _maxLineLength;
const _backslash = 0x5C;
const _newline = 0x0A;
const _backtick = 0x60;

bool _isHighSurrogate(int unit) => unit >= 0xD800 && unit <= 0xDBFF;

final _rule = RegExp(r'^([-*_])(?:\s*\1){2,}$');
final _tableDivider = RegExp(r'^\|?(?:\s*:?-+:?\s*\|)+\s*:?-*:?\s*\|?$');
final _quote = RegExp(r'^(?:>\s?)+');
final _fenceRun = RegExp(r'^(`{3,}|~{3,})');
final _heading = RegExp(r'^#{1,6}\s+');
final _task = RegExp(r'^[-*+]\s+\[[ xX]\]\s+');
final _bullet = RegExp(r'^[-*+]\s+');
final _ordered = RegExp(r'^\d+[.)]\s+');

String _blockPrefix(String line) {
  var result = line
      .replaceFirst(_quote, '')
      .replaceFirst(_heading, '')
      .replaceFirst(_task, '')
      .replaceFirst(_bullet, '')
      .replaceFirst(_ordered, '');
  if (result.startsWith('|')) {
    result = result
        .replaceFirst(RegExp(r'^\|'), '')
        .replaceFirst(RegExp(r'\|$'), '')
        .split('|')
        .map((cell) => cell.trim())
        .where((cell) => cell.isNotEmpty)
        .join('  ');
  }
  return result.trim();
}

final _link = RegExp(r'(!?)\[([^\]]*)\]\(<?([^)\s>]+)>?(?:\s+"[^"]*")?\)');

// Emphasis is unwrapped only when its delimiters hug the text, and `_` only
// at word boundaries, so snake_case names and emoji shortcodes survive.
final _emphasis = [
  RegExp(r'\*\*(?=\S)(.+?)(?<=\S)\*\*'),
  RegExp(r'(?<![A-Za-z0-9_])__(?=\S)(.+?)(?<=\S)__(?![A-Za-z0-9_])'),
  RegExp(r'\*(?=\S)(.+?)(?<=\S)\*'),
  RegExp(r'(?<![A-Za-z0-9_])_(?=\S)(.+?)(?<=\S)_(?![A-Za-z0-9_])'),
  RegExp(r'~~(?=\S)(.+?)(?<=\S)~~'),
  RegExp(r'<u>(.+?)</u>', caseSensitive: false),
];
const _emphasisKinds = [
  PreviewEmphasis.bold,
  PreviewEmphasis.bold,
  PreviewEmphasis.italic,
  PreviewEmphasis.italic,
  PreviewEmphasis.strikethrough,
  PreviewEmphasis.underline,
];

/// Unwraps emphasis in [shielded] text.
String _unwrapEmphasis(String shielded) {
  if (!_hasDelimiter.hasMatch(shielded)) return shielded;
  var result = shielded;
  for (final pattern in _emphasis) {
    result = result.replaceAllMapped(pattern, (m) => m[1]!);
  }
  return result;
}

final _hasDelimiter = RegExp(r'[*_~<]');

// Look ahead so adjacent tokens sharing a colon are both considered.
final _shortcode = RegExp(r'(?=:([a-z0-9_-]+):)', caseSensitive: false);
final _qualifier = RegExp(r'\(([0-9a-f]{64})\)');
final _escapedPunctuation = RegExp(r'\\([!-/:-@\[-`{-~])');

class _PreviewBuilder {
  final Map<String, Set<String>> mentionBindings;
  final Map<String, String> mentionNames;
  final Map<String, String> mentionLabels;
  final Map<String, String> customEmoji;
  final Map<String, String> channelNames;
  final Map<String, ImetaEntry> imetaByUrl;
  final bool links;
  PreviewEmphasis? _style;
  late final RegExp _channel = channelTokenPattern(channelNames.keys);
  final pieces = <PreviewPiece>[];

  _PreviewBuilder({
    required this.mentionBindings,
    required this.mentionNames,
    required this.mentionLabels,
    required this.customEmoji,
    required this.channelNames,
    required this.imetaByUrl,
    required this.links,
  });

  void text(String text) {
    if (text.isEmpty) return;
    final last = pieces.isEmpty ? null : pieces.last;
    if (last is PreviewText && last.emphasis == _style) {
      pieces[pieces.length - 1] = PreviewText(last.text + text, _style);
    } else {
      pieces.add(PreviewText(text, _style));
    }
  }

  void add(PreviewPiece piece) =>
      piece is PreviewText ? text(piece.text) : pieces.add(piece);

  /// One line of prose: inline code is literal, everything else is inline
  /// Markdown. A code span opens at an unescaped run of backticks and closes
  /// at the next run of the same length; a run with no match is literal.
  void line(String line) {
    var prose = 0;
    var cursor = 0;
    while (cursor < line.length) {
      final unit = line.codeUnitAt(cursor);
      if (unit == _backslash) {
        cursor += 2;
        continue;
      }
      if (unit != _backtick) {
        cursor++;
        continue;
      }
      final open = cursor;
      final openEnd = _runEnd(line, open);
      final run = openEnd - open;
      int? close;
      var scan = openEnd;
      while (scan < line.length) {
        if (line.codeUnitAt(scan) != _backtick) {
          scan++;
          continue;
        }
        final end = _runEnd(line, scan);
        if (end - scan == run) {
          close = scan;
          break;
        }
        scan = end;
      }
      if (close == null) {
        cursor = openEnd;
        continue;
      }
      _inline(line.substring(prose, open));
      var code = line.substring(openEnd, close);
      if (code.length > 2 &&
          code.startsWith(' ') &&
          code.endsWith(' ') &&
          code.trim().isNotEmpty) {
        code = code.substring(1, code.length - 1);
      }
      text(code);
      cursor = prose = close + run;
    }
    _inline(line.substring(prose));
  }

  static int _runEnd(String line, int start) {
    var end = start;
    while (end < line.length && line.codeUnitAt(end) == _backtick) {
      end++;
    }
    return end;
  }

  void _inline(String text) {
    final source = shieldMarkdownEscapes(text);
    var start = 0;
    for (final match in _link.allMatches(source)) {
      _prose(source.substring(start, match.start));
      start = match.end;
      final isImage = match[1]!.isNotEmpty;
      final label = reescapeMarkdownEscapes(match[2]!);
      final url = reescapeMarkdownEscapes(match[3]!);
      final imeta = imetaByUrl[normalizeMarkdownDestination(url)];
      final kind =
          classifyMediaUrl(url, imeta: imeta) ??
          (isImage ? MessageMediaKind.image : null);
      // Kept links stay links unless they embed.
      if (kind != null && (isImage || !links)) {
        add(PreviewMedia(kind));
        continue;
      }
      final identity = _identityMention(label, url);
      if (identity != null) {
        add(identity);
        continue;
      }
      final uri = Uri.tryParse(url);
      final deepLink = uri?.scheme == 'buzz'
          ? parseBuzzDeepLink(uri!) ?? parseEntityDeepLink(uri)
          : null;
      if (deepLink is ChannelDeepLink && !links) {
        add(PreviewChannel(buzzChannelLabel(deepLink.channelId, _channelName)));
        continue;
      }
      final shown = label.isEmpty ? url : decodeMarkdownLabelSyntax(label);
      // As in the thread view, a link showing its own URL shows a short label.
      final short = shown == url ? buzzLinkLabel(deepLink, _channelName) : null;
      if (links) {
        add(
          PreviewLink(
            short ?? (shown == url ? url : _unwrapEmphasis(shown)),
            url,
          ),
        );
      } else if (short != null) {
        this.text(short);
      } else {
        _tokens(_unwrapEmphasis(shieldMarkdownEscapes(shown)));
      }
    }
    _prose(source.substring(start));
  }

  /// Shielded prose between links. With [links], each outermost emphasis run
  /// keeps its style; emphasis nested inside it is unwrapped.
  void _prose(String source) {
    var start = 0;
    while (links) {
      ({Match match, PreviewEmphasis kind})? first;
      for (final (index, pattern) in _emphasis.indexed) {
        final match = pattern.allMatches(source, start).firstOrNull;
        if (match != null &&
            (first == null || match.start < first.match.start)) {
          first = (match: match, kind: _emphasisKinds[index]);
        }
      }
      if (first == null) break;
      _tokens(_unwrapEmphasis(source.substring(start, first.match.start)));
      _style = first.kind;
      _tokens(_unwrapEmphasis(first.match[1]!));
      _style = null;
      start = first.match.end;
    }
    _tokens(_unwrapEmphasis(source.substring(start)));
  }

  String? _channelName(String channelId) {
    for (final entry in channelNames.entries) {
      if (entry.value == channelId) return entry.key;
    }
    return null;
  }

  /// [shieldMarkdownEscapes]ed plain text with mention, custom emoji and channel tokens.
  void _tokens(String source) {
    if (source.isEmpty) return;
    final found = <({int start, int end, PreviewPiece piece})>[];
    if (mentionBindings.isNotEmpty && source.contains('@')) {
      for (final range in mentionOccurrences(source, mentionBindings.keys)) {
        final piece = _mention(
          range.label,
          unshieldMarkdownEscapes(source.substring(range.start + 1, range.end)),
        );
        if (piece != null) {
          found.add((start: range.start, end: range.end, piece: piece));
        }
      }
    }
    if (customEmoji.isNotEmpty && source.contains(':')) {
      for (final match in _shortcode.allMatches(source)) {
        final shortcode = match[1]!.toLowerCase();
        final url = customEmoji[shortcode];
        if (url == null) continue;
        found.add((
          start: match.start,
          end: match.start + shortcode.length + 2,
          piece: PreviewEmoji(shortcode: shortcode, url: url),
        ));
      }
    }
    if (source.contains('#')) {
      for (final match in _channel.allMatches(source)) {
        found.add((
          start: match.start,
          end: match.end,
          piece: PreviewChannel(match[0]!.substring(1)),
        ));
      }
    }
    found.sort((a, b) => a.start.compareTo(b.start));
    var cursor = 0;
    for (final token in found) {
      if (token.start < cursor) continue;
      text(unshieldMarkdownEscapes(source.substring(cursor, token.start)));
      add(token.piece);
      cursor = token.end;
    }
    text(unshieldMarkdownEscapes(source.substring(cursor)));
  }

  /// Mirrors the thread view's identity-link pill: the name its key resolves
  /// to, else the label written into the link. Null for any other link.
  PreviewMention? _identityMention(String label, String url) {
    final pubkey = mentionIdentityLinkKey(url);
    if (pubkey == null) return null;
    final written = decodeMarkdownLabelSyntax(label)
        .replaceAllMapped(_escapedPunctuation, (m) => m[1]!)
        .replaceAll('\u00A0', ' ');
    if (!isMentionIdentityLabel(written)) return null;
    final name =
        mentionLabels[pubkey] ??
        mentionIdentityLinkName(pubkey, mentionNames[pubkey]);
    final fullLabel = name ?? written.substring(1);
    return PreviewMention(
      pubkey: pubkey,
      label: _shortQualifier(fullLabel),
      semanticsLabel: fullLabel,
    );
  }

  static String _shortQualifier(String label) => label.replaceAllMapped(
    _qualifier,
    (m) => '(${m[1]!.substring(0, 8)}…${m[1]!.substring(60)})',
  );

  /// Mirrors the thread view's mention chip: an ambiguous label stays text.
  PreviewMention? _mention(String label, String typed) {
    final matches = mentionBindings[label] ?? const <String>{};
    if (matches.length != 1) return null;
    final pubkey = matches.single;
    final displayName = _qualifier.hasMatch(label)
        ? typed
        : mentionLabels[pubkey] ?? mentionNames[pubkey];
    final fullLabel = displayName ?? typed;
    return PreviewMention(
      pubkey: pubkey,
      label: _shortQualifier(fullLabel),
      semanticsLabel: fullLabel,
    );
  }
}
