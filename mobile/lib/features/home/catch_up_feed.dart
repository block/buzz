import 'dart:async';

import 'package:flutter/foundation.dart';

import '../channels/dm_channel_labels.dart';
import '../../shared/identity_names/identity_names_provider.dart';
import '../channels/channel_messages_provider.dart';
import '../channels/timeline_message.dart';
import '../channels/thread_replies_provider.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/me/me_sync.dart';
import '../../shared/theme/community_theme_preference.dart';
import '../../shared/theme/theme_provider.dart';
import '../../shared/read_state/read_state_provider.dart';
import '../../shared/relay/relay.dart';
import '../activity/activity_provider.dart';
import '../activity/inbox_item.dart';
import '../activity/inbox_local_state_provider.dart';
import '../activity/inbox_read_state.dart';
import '../channels/channel.dart';
import '../../shared/relay/thread_reference.dart';
import '../channels/channels_provider.dart';
import '../channels/unread_badge/observed_unread_event.dart';

/// One recap and the message read markers it covers.
typedef CatchUpEntry = ({
  String id,
  Channel channel,
  String messageId,
  String? threadId,
  String replyHeadId,
  String replyRootId,
  String section,
  String source,
  String title,
  List<NostrEvent> channelMessages,
  String message,
  List<List<String>> tags,
  String author,
  String kind,
  int at,
  Map<String, int> marks,
});

/// A message whose reactions can appear in a Home recap.
typedef CatchUpReactionTarget = ({String channelId, String messageId});

/// Read auxiliary events once for the message and parent IDs of a channel's
/// current recaps, without opening the full conversation to fill Home.
final catchUpChannelReactionHistoryProvider = FutureProvider.autoDispose
    .family<List<NostrEvent>, String>((ref, channelId) async {
      ref.watch(relayConfigProvider);
      ref.watch(myPubkeyProvider);
      final connected = ref.watch(
        relaySessionProvider.select((s) => s.status == SessionStatus.connected),
      );
      final ids = ref.watch(_recapMessageIdsProvider(channelId));
      if (!connected || ids.isEmpty) return const [];
      final session = ref.read(relaySessionProvider.notifier);
      // Start the live stream before reading history so they overlap.
      await ref.watch(_liveRecapReactionsProvider(channelId).future);
      if (!ref.mounted) return const [];
      return readChannelMessageAux(session, channelId, ids.split('\n'));
    });

final _recapMessageIdsProvider = Provider.autoDispose.family<String, String>(
  (ref, channelId) => ref.watch(
    catchUpFeedProvider.select((entries) {
      final ids = <String>{
        for (final entry in entries)
          if (entry.channel.id == channelId) ...[
            entry.messageId,
            entry.replyHeadId,
            for (final message in entry.channelMessages) message.id,
          ],
      }.toList()..sort();
      return ids.join('\n');
    }),
  ),
);

final _liveRecapReactionsProvider = StreamProvider.autoDispose
    .family<List<NostrEvent>, String>((ref, channelId) {
      ref.watch(relayConfigProvider);
      ref.watch(myPubkeyProvider);
      final connected = ref.watch(
        relaySessionProvider.select((s) => s.status == SessionStatus.connected),
      );
      final ids = ref.watch(_recapMessageIdsProvider(channelId));
      if (!connected || ids.isEmpty) return Stream.value(const []);
      final targets = ids.split('\n').toSet();
      final session = ref.read(relaySessionProvider.notifier);
      final controller = StreamController<List<NostrEvent>>();
      final events = <String, NostrEvent>{};
      VoidCallback? closeSubscription;
      ref.onDispose(() {
        closeSubscription?.call();
        unawaited(controller.close());
      });
      unawaited(() async {
        try {
          final close = await session.subscribe(
            NostrFilter(
              kinds: const [
                EventKind.reaction,
                EventKind.deletion,
                EventKind.nip29DeleteEvent,
              ],
              tags: {
                '#h': [channelId],
              },
              limit: 0,
            ),
            (event) {
              if (!ref.mounted) return;
              // Buzz routes tagless reactions and deletions by their stored
              // channel. Their signed payload often has no #h tag.
              if (event.channelId != null && event.channelId != channelId) {
                return;
              }
              if (event.kind == EventKind.reaction &&
                  !targets.contains(
                    event.tags
                        .where((tag) => tag.length > 1 && tag.first == 'e')
                        .lastOrNull?[1],
                  )) {
                return;
              }
              events[event.id] = event;
              // History remains the source for earlier events. Keep this
              // lightweight subscription's replay buffer bounded.
              if (events.length > 200) events.remove(events.keys.first);
              controller.add(events.values.toList());
            },
          );
          if (ref.mounted) {
            closeSubscription = close;
            controller.add(events.values.toList());
          } else {
            close();
          }
        } catch (error, stack) {
          if (ref.mounted) controller.addError(error, stack);
        }
      }());
      return controller.stream;
    });

final catchUpReactionsProvider = Provider.autoDispose
    .family<List<TimelineReaction>, CatchUpReactionTarget>((ref, target) {
      final history =
          ref
              .watch(catchUpChannelReactionHistoryProvider(target.channelId))
              .value ??
          const <NostrEvent>[];
      final live =
          ref.watch(_liveRecapReactionsProvider(target.channelId)).value ??
          const <NostrEvent>[];
      final events = mergeThreadEvents(
        history,
        live.where(
          (e) =>
              e.kind == EventKind.reaction ||
              e.kind == EventKind.deletion ||
              e.kind == EventKind.nip29DeleteEvent,
        ),
      );
      final deleted = {
        for (final e in events)
          if (e.kind == EventKind.deletion ||
              e.kind == EventKind.nip29DeleteEvent)
            for (final tag in e.tags)
              if (tag.length >= 2 && tag.first == 'e') tag[1],
      };
      return timelineReactionsByMessage(
            events,
            deleted,
            ref.watch(myPubkeyProvider),
          )[target.messageId] ??
          const [];
    });

final catchUpParentProvider = FutureProvider.autoDispose
    .family<NostrEvent?, ({String channelId, String messageId})>((
      ref,
      target,
    ) async {
      ref.watch(relayConfigProvider);
      ref.watch(myPubkeyProvider);
      final events = await ref
          .watch(relaySessionProvider.notifier)
          .fetchHistory(
            NostrFilter(
              ids: [target.messageId],
              kinds: EventKind.channelMessageEventKinds,
              tags: {
                '#h': [target.channelId],
              },
              limit: 1,
            ),
          );
      return events
          .where(
            (event) =>
                event.id == target.messageId &&
                event.channelId == target.channelId,
          )
          .firstOrNull;
    });

final _unreadHistoryReadyProvider = FutureProvider<bool>((ref) async {
  ref.watch(myPubkeyProvider);
  ref.watch(relayConfigProvider);
  final connected = ref.watch(
    relaySessionProvider.select(
      (session) => session.status == SessionStatus.connected,
    ),
  );
  final listed = ref.watch(
    channelsProvider.select(
      (channels) => !channels.isLoading && channels.asData != null,
    ),
  );
  if (!connected || !listed) return false;
  await ref.watch(channelsProvider.notifier).waitForUnreadCatchUp();
  return true;
});

final catchUpCountReadyProvider = Provider<bool>((ref) {
  final history = ref.watch(_unreadHistoryReadyProvider);
  final activity = ref.watch(activityProvider);
  return !history.isLoading &&
      history.asData?.value == true &&
      !activity.isLoading &&
      activity.asData?.value.complete == true &&
      ref.watch(readStateProvider).isReady;
});

final catchUpCountProvider = Provider<int?>((ref) {
  final pubkey = ref.watch(myPubkeyProvider);
  if (pubkey == null) return null;
  final relay = normalizeCommunityRelayUrl(
    ref.watch(relayConfigProvider).baseUrl,
  );
  final key =
      'home_update_count:${pubkey.toLowerCase()}:${Uri.encodeComponent(relay)}';
  final prefs = ref.watch(savedPrefsProvider);
  final cached = prefs.getInt(key);
  final ready = ref.watch(catchUpCountReadyProvider);
  final count = ref.watch(
    catchUpFeedProvider.select((entries) => entries.length),
  );
  if (!ready) return count > 0 ? count : cached;
  if (count != cached) unawaited(prefs.setInt(key, count));
  return count;
});

final _homeInboxProvider = Provider(
  (ref) => ref.watch(activityProvider).asData == null
      ? ref.watch(observedInboxItemsProvider)
      : ref.watch(inboxItemsProvider),
);

/// Joined-channel recaps and addressed activity for the active identity.
final catchUpFeedProvider = Provider<List<CatchUpEntry>>((ref) {
  final channels = ref.watch(channelsProvider).asData?.value ?? [];
  final reads = ref.watch(readStateProvider);
  final legacy = ref.watch(meGroupsProvider).asData?.value.channels ?? [];
  if (!reads.isReady) return [];
  final result = <CatchUpEntry>[];
  final observed = ref
      .read(channelsProvider.notifier)
      .observedUnreadEventsByChannel;
  final joined = {
    for (final c in channels)
      if (c.isMember && !c.isArchived) c.id: c,
  };
  final dmInbox = <String, Map<String, NostrEvent>>{};
  final local = ref.watch(inboxLocalStateProvider);
  final viewer = ref.watch(myPubkeyProvider);
  for (final row in ref.watch(_homeInboxProvider)) {
    final channel = joined[row.item.channelId];
    if (channel == null ||
        !channel.isDm ||
        isInboxItemDone(
          row,
          markerOf: reads.effectiveTimestamp,
          rawMarkerOf: (id) => reads.contexts[id],
          localUnreadOverrides: local.unreadBaselines,
          localDoneSet: local.doneIds,
        )) {
      continue;
    }
    for (final e in [row.item, ...row.groupItems]) {
      if (!EventKind.channelMessageEventKinds.contains(e.kind) ||
          e.pubkey == viewer ||
          e.displayContent.trim().isEmpty ||
          (isInboxEventRead(e, markerOf: reads.effectiveTimestamp) &&
              !local.unreadBaselines.containsKey(e.id))) {
        continue;
      }
      (dmInbox[channel.id] ??= {})[e.id] = NostrEvent(
        id: e.id,
        kind: e.kind,
        pubkey: e.pubkey,
        createdAt: e.createdAt,
        content: e.displayContent,
        tags: e.tags,
        sig: '',
      );
    }
  }
  for (final c in joined.values) {
    final events = <NostrEvent>[];
    for (final record
        in observed[c.id]?.values ?? const <ObservedUnreadEvent>[]) {
      final event = record.recapEvent;
      if (event != null &&
          event.content.trim().isNotEmpty &&
          event.createdAt >
              (observedUnreadEventReadAt(
                    record,
                    c.id,
                    reads.effectiveTimestamp,
                  ) ??
                  0)) {
        events.add(event);
      }
    }
    if (c.isDm) {
      final messages = {...?dmInbox[c.id], for (final e in events) e.id: e};
      final groups = <String?, List<NostrEvent>>{};
      for (final e in messages.values) {
        (groups[threadReferenceOf(e.tags).parentId] ??= []).add(e);
      }
      for (final group in groups.entries) {
        final sorted = group.value
          ..sort((a, b) => a.createdAt.compareTo(b.createdAt));
        final latest = sorted.last;
        final peer = resolveDmChannelDisplayLabel(
          c,
          currentPubkey: viewer,
          names: ref.watch(identityNameSourcesProvider),
        );
        final source =
            'DM with ${isGenericDmChannelName(peer) ? ref.watch(identityNameSourcesProvider).scope([latest.pubkey]).labelFor(latest.pubkey) : peer}';
        result.add((
          id: group.key == null
              ? 'source:${c.id}'
              : 'dm-thread:${c.id}:${group.key}',
          channel: c,
          messageId: latest.id,
          replyHeadId: group.key ?? latest.id,
          replyRootId: threadReferenceOf(latest.tags).rootId ?? latest.id,
          threadId: group.key,
          section: 'DMs',
          source: source,
          title: source,
          channelMessages: group.key == null ? sorted : const <NostrEvent>[],
          message: latest.content,
          tags: latest.tags,
          author: latest.pubkey,
          kind: 'Source',
          at: latest.createdAt,
          marks: {for (final e in sorted) e.id: e.createdAt},
        ));
      }
      continue;
    }
    events.sort((a, b) => b.createdAt.compareTo(a.createdAt));
    if (events.isEmpty) continue;
    final latest = events.first;
    final solo = c.isSoloChat(legacy);
    result.add((
      id: 'source:${c.id}',
      channel: c,
      messageId: latest.id,
      replyHeadId: threadReferenceOf(latest.tags).parentId ?? latest.id,
      replyRootId: threadReferenceOf(latest.tags).rootId ?? latest.id,
      threadId: isBroadcastReply(latest.tags)
          ? null
          : threadReferenceOf(latest.tags).parentId,
      section: solo ? 'Solo' : 'Channels',
      source: solo ? c.name : '#${c.name}',
      title: solo
          ? c.name
          : '${events.length} unread ${events.length == 1 ? 'message' : 'messages'}',
      channelMessages: events.reversed.toList(),
      message: latest.content,
      tags: latest.tags,
      author: latest.pubkey,
      kind: 'Source',
      at: latest.createdAt,
      marks: {for (final e in events) e.id: e.createdAt},
    ));
  }
  result.addAll(
    ref
        .watch(_unreadConversationActivityProvider)
        .where((item) => !item.channel.isDm),
  );
  result.sort(
    (a, b) => a.section == b.section
        ? b.at.compareTo(a.at)
        : a.section.compareTo(b.section),
  );
  return result;
});

/// Unread mentions and thread replies addressed to this account.
final _unreadConversationActivityProvider = Provider<List<CatchUpEntry>>((ref) {
  final channels = ref.watch(channelsProvider).asData?.value ?? [];
  final reads = ref.watch(readStateProvider);
  final local = ref.watch(inboxLocalStateProvider);
  final legacy = ref.watch(meGroupsProvider).asData?.value.channels ?? [];
  final inbox = ref.watch(_homeInboxProvider);
  if (!reads.isReady) return [];
  final joined = {
    for (final c in channels)
      if (c.isMember && !c.isArchived) c.id: c,
  };
  final result = <CatchUpEntry>[];
  for (final row in inbox) {
    final e = row.item;
    final c = joined[e.channelId];
    if (c == null ||
        isInboxItemDone(
          row,
          markerOf: reads.effectiveTimestamp,
          rawMarkerOf: (id) => reads.contexts[id],
          localUnreadOverrides: local.unreadBaselines,
          localDoneSet: local.doneIds,
        )) {
      continue;
    }
    final events = {
      for (final event in [e, ...row.groupItems]) event.id: event,
    };
    final unread = events.values.where(
      (event) =>
          !isInboxEventRead(event, markerOf: reads.effectiveTimestamp) ||
          local.unreadBaselines.containsKey(event.id),
    );
    final replies =
        unread
            .where(
              (event) =>
                  event.category != 'mention' &&
                  (isThreadReply(event.tags) || isChannelSentReply(event.tags)),
            )
            .toList()
          ..sort((a, b) => b.createdAt.compareTo(a.createdAt));
    for (final event in [
      ...unread.where((event) => event.category == 'mention'),
      if (replies.isNotEmpty) replies.first,
    ]) {
      final mention = event.category == 'mention';
      result.add((
        id: mention ? event.id : 'thread:${row.conversationId}',
        channel: c,
        messageId: event.id,
        replyHeadId: threadReferenceOf(event.tags).parentId ?? event.id,
        replyRootId: threadReferenceOf(event.tags).rootId ?? event.id,
        threadId: isBroadcastReply(event.tags) && row.threadRootId == null
            ? null
            : threadReferenceOf(event.tags).parentId,
        section: mention ? 'Mentions' : 'Thread replies',
        source: c.isSoloChat(legacy) || c.isDm ? c.name : '#${c.name}',
        title: event.displayContent,
        channelMessages: const <NostrEvent>[],
        message: event.displayContent,
        tags: event.tags,
        author: event.pubkey,
        kind: mention ? 'Mentions' : 'Threads',
        at: event.createdAt,
        marks: {
          for (final item in mention ? [event] : replies)
            item.id: item.createdAt,
        },
      ));
    }
  }
  return result;
});
