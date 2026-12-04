import 'package:flutter/foundation.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../../shared/read_state/read_state_format.dart';
import '../../../shared/read_state/read_state_provider.dart';
import '../../../shared/relay/nostr_models.dart';
import '../../activity/activity_provider.dart';
import '../../activity/inbox_item.dart';
import '../../activity/inbox_local_state_provider.dart';
import '../../activity/inbox_read_state.dart';

/// The fixed order of the activity sections at the top of Messages.
enum MessagesActivitySection {
  mentions('Mentions'),
  threads('Threads'),
  unread('Unread');

  const MessagesActivitySection(this.label);

  final String label;

  /// The persisted collapse-state key for this section.
  String get key => 'activity-$label';
}

/// The message and (when applicable) thread head that a promoted row opens.
typedef MessagesActivityTarget = ({
  MessagesActivitySection section,
  String messageId,
  String? threadHeadId,
  int at,
});

final messagesActivityItemsProvider = Provider.autoDispose((ref) {
  return ref.watch(activityProvider.select((feed) => feed.asData == null))
      ? ref.watch(observedInboxItemsProvider)
      : ref.watch(inboxItemsProvider);
});

final messagesActivityTargetsProvider =
    NotifierProvider.autoDispose<
      _MessagesActivityTargets,
      Map<String, MessagesActivityTarget>
    >(_MessagesActivityTargets.new);

class _MessagesActivityTargets
    extends Notifier<Map<String, MessagesActivityTarget>> {
  @override
  bool updateShouldNotify(
    Map<String, MessagesActivityTarget> previous,
    Map<String, MessagesActivityTarget> next,
  ) => !mapEquals(previous, next);

  @override
  Map<String, MessagesActivityTarget> build() {
    final read = ref.watch(readStateProvider);
    if (!read.isReady) return const {};
    final local = ref.watch(inboxLocalStateProvider);
    final items = ref.watch(messagesActivityItemsProvider);
    final targets = <String, MessagesActivityTarget>{};
    for (final row in items) {
      late final rawReadAt = inboxItemReadAt(
        row,
        markerOf: (id) => read.contexts[id],
      );
      // The inbox includes its representative event in groupItems.
      for (final event in row.groupItems) {
        final channelId = event.channelId;
        if (channelId == null ||
            (event.kind != EventKind.streamMessage &&
                event.kind != EventKind.streamMessageV2)) {
          continue;
        }
        final section = switch (event.category) {
          'mention' => MessagesActivitySection.mentions,
          'activity'
              when isThreadReply(event.tags) ||
                  isChannelSentReply(event.tags) =>
            MessagesActivitySection.threads,
          _ => null,
        };
        if (section == null) continue;
        final baseline = local.unreadBaselines[event.id];
        if (!read.isForcedUnread(msgContextKey(event.id)) &&
            isInboxEventRead(event, markerOf: read.effectiveTimestamp) &&
            (baseline == null || rawReadAt > baseline)) {
          continue;
        }
        final previous = targets[channelId];
        if (previous != null) {
          final priority = section.index.compareTo(previous.section.index);
          if (priority > 0) continue;
          if (priority == 0) {
            if (event.createdAt < previous.at) continue;
            if (event.createdAt == previous.at &&
                event.id.compareTo(previous.messageId) >= 0) {
              continue;
            }
          }
        }
        targets[channelId] = (
          section: section,
          messageId: event.id,
          // Broadcast replies are visible in the channel's own timeline.
          threadHeadId: isThreadReply(event.tags)
              ? threadReferenceOf(event.tags).parentId
              : null,
          at: event.createdAt,
        );
      }
    }
    return targets;
  }
}
