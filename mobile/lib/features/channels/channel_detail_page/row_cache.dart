part of '../channel_detail_page.dart';

/// Stable closure returning the latest formatted timeline snapshot at tap time,
/// so cached rows do not capture `allMessages` in their inputs.
List<TimelineMessage> Function() _useAllMessagesReader(
  List<TimelineMessage> allMessages,
) {
  final latest = useRef(allMessages);
  latest.value = allMessages;
  return useMemoized(
    () =>
        () => latest.value,
    const [],
  );
}

/// Built timeline rows, kept for reuse.
///
/// A rebuild of the message list (a new bottom inset as the composer grows
/// or the keyboard moves, a live event arriving on another row, or a page
/// dependency settling after a reconnect) builds new row widgets, and Flutter
/// rebuilds every visible row for them. Returning the previous widget instead
/// skips that work. Anything a row reads from providers still rebuilds it
/// through its own watch.
_RowCache _useRowCache(_MessageList list, List<Object?> pageInputs) {
  final cache = useMemoized(_RowCache.new);
  cache.retainFor(list, pageInputs);
  return cache;
}

class _RowCache {
  static const _limit = 400;

  // Dart's default Map preserves insertion order, so remove+reinsert tracks
  // recency for O(1) LRU eviction.
  final Map<String, _BuiltRow> _rows = {};
  List<Object?> _shared = const [];

  /// Starts over when anything every row is built from has changed.
  void retainFor(_MessageList list, List<Object?> pageInputs) {
    final shared = [
      ...pageInputs,
      list.channelId,
      list.currentPubkey,
      list.isMember,
      list.isArchived,
      list.composerFocusNode,
      list.restoreComposerFocus,
      list.welcomeAgent,
      list.notifier.reachedOldest,
      TypingMotionPreview.enabled,
    ];
    if (_sameInputs(_shared, shared)) return;
    _rows.clear();
    _shared = shared;
  }

  /// The row built for [message] from the same [inputs], if any.
  Widget? reuse(TimelineMessage message, List<Object?> inputs) {
    final row = _rows[message.id];
    if (row == null || !identical(row.message, message)) return null;
    if (!_sameInputs(row.inputs, inputs)) return null;
    _rows.remove(message.id);
    _rows[message.id] = row;
    return row.widget;
  }

  Widget keep(TimelineMessage message, List<Object?> inputs, Widget widget) {
    _rows.remove(message.id);
    while (_rows.length >= _limit) {
      _rows.remove(_rows.keys.first);
    }
    _rows[message.id] = (message: message, inputs: inputs, widget: widget);
    return widget;
  }
}

typedef _BuiltRow = ({
  TimelineMessage message,
  List<Object?> inputs,
  Widget widget,
});

typedef _RowDisplayFlags = ({
  bool showDayDivider,
  bool showAuthor,
  bool showAvatar,
  bool endsDay,
});

/// Derives the neighbor-dependent flags for a main-timeline row so [_rowInputs]
/// depends only on visual boundaries rather than neighbor object identity.
_RowDisplayFlags _rowDisplayFlags(
  List<List<MainTimelineEntry>> displayEntries,
  int chronIdx,
) {
  final message = displayEntries[chronIdx].first.message;
  final prevMessage = chronIdx > 0
      ? displayEntries[chronIdx - 1].first.message
      : null;
  final nextMessage = chronIdx + 1 < displayEntries.length
      ? displayEntries[chronIdx + 1].first.message
      : null;
  final showDayDivider =
      prevMessage == null ||
      !isSameDay(prevMessage.createdAt, message.createdAt);
  final showAuthor =
      !message.isSystem &&
      (message.hasAttachments ||
          prevMessage?.hasAttachments == true ||
          prevMessage == null ||
          prevMessage.isSystem ||
          showDayDivider ||
          prevMessage.pubkey.toLowerCase() != message.pubkey.toLowerCase() ||
          (message.createdAt - prevMessage.createdAt) > 300);
  final showAvatar =
      message.hasAttachments ||
      nextMessage == null ||
      nextMessage.isSystem ||
      nextMessage.hasAttachments ||
      !isSameDay(message.createdAt, nextMessage.createdAt) ||
      nextMessage.pubkey.toLowerCase() != message.pubkey.toLowerCase() ||
      nextMessage.createdAt - message.createdAt > 300;
  final endsDay =
      nextMessage != null &&
      !isSameDay(message.createdAt, nextMessage.createdAt);
  return (
    showDayDivider: showDayDivider,
    showAuthor: showAuthor,
    showAvatar: showAvatar,
    endsDay: endsDay,
  );
}

/// Everything one timeline row is built from beyond the shared inputs.
///
/// [rowInputs] holds the derived neighbor flags (day divider, author, avatar,
/// edge position) and anything else particular to the row.
List<Object?> _rowInputs(
  List<MainTimelineEntry> entryGroup,
  List<Object?> rowInputs,
) {
  final first = entryGroup.first;
  final summary = first.summary;
  return [
    for (final input in rowInputs)
      if (input is Iterable) ...[input.length, ...input] else input,
    first.huddleEndedAt,
    summary?.replyCount,
    summary?.isLowerBound,
    summary?.isCountPending,
    summary?.lastReplyAt,
    ...?summary?.participantPubkeys,
    entryGroup.length,
    DateUtils.dateOnly(DateTime.now()), // Today and Yesterday dividers
    for (final grouped in entryGroup) grouped.message,
  ];
}

bool _sameInputs(List<Object?> a, List<Object?> b) {
  if (a.length != b.length) return false;
  for (var i = 0; i < a.length; i++) {
    if (!identical(a[i], b[i]) && a[i] != b[i]) return false;
  }
  return true;
}
