import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/read_state/read_state_format.dart';
import '../../shared/read_state/read_state_provider.dart';
import 'channels_provider.dart';
import 'thread_replies_provider.dart';
import 'timeline_message.dart';
import 'unread_badge/observed_unread_event.dart';

/// Captures unread evidence on entry so reading replies cannot move the line.
(bool, String?) useThreadUnreadDivider(
  WidgetRef ref,
  ({ThreadRepliesArgs scope, String headId}) thread,
  List<TimelineMessage>? confirmedReplies,
) {
  final args = thread.scope;
  final readStateReady = ref.watch(
    readStateProvider.select((state) => state.isReady),
  );
  final unreadIds = useMemoized(() {
    if (!readStateReady) return null;
    final readState = ref.read(readStateProvider);
    final observed = ref
        .read(channelsProvider.notifier)
        .observedUnreadEventsByChannel[args.channelId];
    return {
      for (final event in observed?.values ?? const <ObservedUnreadEvent>[])
        if (event.rootId == args.rootId &&
            event.createdAt >
                (observedUnreadEventReadAt(
                      event,
                      args.channelId,
                      readState.effectiveTimestamp,
                    ) ??
                    0))
          event.id,
      for (final entry in readState.forcedUnreadContexts.entries)
        if (entry.value == args.channelId &&
            entry.key.startsWith(msgContextPrefix))
          entry.key.substring(msgContextPrefix.length),
    };
  }, [thread, readStateReady]);
  final repliesReady = confirmedReplies != null;
  final boundary = useMemoized(() {
    if (confirmedReplies == null || unreadIds == null || unreadIds.isEmpty) {
      return null;
    }
    return confirmedReplies
        .where((reply) => unreadIds.contains(reply.id))
        .firstOrNull
        ?.id;
  }, [thread, repliesReady, unreadIds]);
  return (readStateReady, boundary);
}
