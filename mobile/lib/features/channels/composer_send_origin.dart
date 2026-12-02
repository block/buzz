import 'dart:async';

import 'package:flutter/widgets.dart';

import '../../shared/drafts/compose_drafts_provider.dart';

/// Wire content and ordered tags, ready for signing at delivery.
typedef PreparedComposerMessage = ({String content, List<List<String>> tags});

/// The wire payload and editor snapshot of a recovered draft in the Solo queue.
class PreparedComposerDraft {
  const PreparedComposerDraft(this.message, this.text, this.bindings);

  final PreparedComposerMessage message;
  final String text;
  final List<ComposeDraftMention> bindings;

  /// Restores the snapshot embedded in a durable Solo queue row.
  static PreparedComposerDraft? fromJson(Object? raw) {
    if (raw == null) return null;
    final data = raw as Map<String, dynamic>;
    final text = data['editorText'] as String;
    return PreparedComposerDraft(
      (
        content: data['content'] as String,
        tags: [
          for (final tag in data['tags'] as List) (tag as List).cast<String>(),
        ],
      ),
      text,
      [
        for (final binding in data['bindings'] as List)
          ?ComposeDraftMention.fromJson(binding, text),
      ],
    );
  }
}

/// Carries submitted composer geometry through asynchronous send preparation.
class ComposerSendOrigin {
  static final _zoneKey = Object();

  static final _draftKey = Object();
  static ({String text, List<Map<String, dynamic>> bindings, String wireText})?
  get draft =>
      Zone.current[_draftKey]
          as ({
            String text,
            List<Map<String, dynamic>> bindings,
            String wireText,
          })?;
  static Future<void> withDraft(
    String text,
    List<Map<String, dynamic>> bindings,
    String wireText,
    Future<void> Function() send,
  ) => runZoned(
    send,
    zoneValues: {
      _draftKey: (text: text, bindings: bindings, wireText: wireText),
    },
  );

  static final _preparedTagsKey = Object();

  /// Exact wire tags carried through the Solo submission owner.
  static List<List<String>>? get preparedTags =>
      Zone.current[_preparedTagsKey] as List<List<String>>?;

  /// Scope prepared tags to one submission, including an individual replay.
  static Future<void> withPreparedTags(
    List<List<String>> tags,
    Future<void> Function() send,
  ) => runZoned(send, zoneValues: {_preparedTagsKey: tags});

  static final _insertionKey = Object();

  static Future<void> uponLocalInsertion(
    VoidCallback inserted,
    Future<void> Function() send,
  ) => runZoned(send, zoneValues: {_insertionKey: inserted});

  static void didInsertLocalMessage() =>
      (Zone.current[_insertionKey] as VoidCallback?)?.call();

  /// Captures only geometry; no draft or identity data is retained.
  static Rect? capture(GlobalKey key) {
    final box = key.currentContext?.findRenderObject();
    return box is RenderBox && box.hasSize && box.attached
        ? box.localToGlobal(Offset.zero) & box.size
        : null;
  }

  /// Geometry for this send, isolated from other concurrent submissions.
  static Rect? get current => Zone.current[_zoneKey] as Rect?;

  /// Retains the submitted surface until this send creates its local claim.
  static Future<void> run(Rect? origin, Future<void> Function() send) =>
      runZoned(send, zoneValues: {_zoneKey: origin});
}
