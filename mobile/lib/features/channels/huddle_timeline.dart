import 'channel_window.dart';
import 'timeline_message.dart';

/// Endings collapse only when a visible start card represents them and no
/// reactions on the ending need their own interactive surface.
bool isCollapsedHuddleEnding(
  TimelineMessage message,
  Iterable<TimelineMessage> loaded,
) {
  final event = message.systemEvent;
  if (event?.type != SystemEventType.huddleEnded ||
      event?.ephemeralChannelId == null ||
      message.reactions.isNotEmpty) {
    return false;
  }
  return loaded.any(
    (start) =>
        start.parentId == null &&
        start.systemEvent?.type == SystemEventType.huddleStarted &&
        start.systemEvent?.ephemeralChannelId == event!.ephemeralChannelId &&
        start.createdAt <= message.createdAt,
  );
}

/// Filters hidden membership notices and collapsed huddle endings without
/// rescanning the timeline per ending, and computes each huddle start's
/// earliest matching `huddleEnded` timestamp.
({List<TimelineMessage> visible, Map<String, int> huddleEndedAtByStartId})
filterVisibleMainTimelineMessages(List<TimelineMessage> messages) {
  Map<String, int>? earliestVisibleStartByRoom;
  Map<String, List<int>>? endTimesByRoom;
  for (final message in messages) {
    final event = message.systemEvent;
    if (event == null) continue;
    final room = event.ephemeralChannelId;
    if (room == null) continue;
    if (event.type == SystemEventType.huddleStarted &&
        message.parentId == null) {
      final map = earliestVisibleStartByRoom ??= <String, int>{};
      final existing = map[room];
      if (existing == null || message.createdAt < existing) {
        map[room] = message.createdAt;
      }
    } else if (event.type == SystemEventType.huddleEnded) {
      ((endTimesByRoom ??= <String, List<int>>{})[room] ??= <int>[]).add(
        message.createdAt,
      );
    }
  }

  final visible = <TimelineMessage>[];
  Map<String, int>? endedAtByStartId;
  for (final message in messages) {
    if (isHiddenMembershipNotice(message)) continue;
    final event = message.systemEvent;
    if (event != null) {
      final room = event.ephemeralChannelId;
      if (event.type == SystemEventType.huddleEnded &&
          room != null &&
          message.reactions.isEmpty) {
        final earliestStart = earliestVisibleStartByRoom?[room];
        if (earliestStart != null && earliestStart <= message.createdAt) {
          continue;
        }
      } else if (event.type == SystemEventType.huddleStarted &&
          room != null &&
          endTimesByRoom != null) {
        final endTimes = endTimesByRoom[room];
        if (endTimes != null) {
          int? earliestEnd;
          for (final endTime in endTimes) {
            if (endTime >= message.createdAt &&
                (earliestEnd == null || endTime < earliestEnd)) {
              earliestEnd = endTime;
            }
          }
          if (earliestEnd != null) {
            (endedAtByStartId ??= <String, int>{})[message.id] = earliestEnd;
          }
        }
      }
    }
    visible.add(message);
  }
  return (
    visible: visible,
    huddleEndedAtByStartId: endedAtByStartId ?? const {},
  );
}

/// Builds visible main-timeline entries with single-pass huddle-end collapsing
/// and per-start `huddleEndedAt` metadata attached to each [MainTimelineEntry].
List<MainTimelineEntry> buildVisibleMainTimelineEntries(
  List<TimelineMessage> messages, {
  Map<String, ChannelWindowThreadSummary>? relaySummaries,
  bool flat = false,
}) {
  final filtered = filterVisibleMainTimelineMessages(messages);
  return buildMainTimelineEntries(
    filtered.visible,
    relaySummaries: relaySummaries,
    huddleEndedAtByStartId: filtered.huddleEndedAtByStartId,
    flat: flat,
  );
}
