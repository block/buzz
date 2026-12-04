import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/relay/relay.dart';
import 'channel_event_order.dart';
import 'channel_messages_provider.dart';
import 'channel_window.dart';
import 'me/me_messages_provider.dart';
import 'saved_channel_page.dart';

class _ChannelThreadSummariesNotifier
    extends Notifier<Map<String, ChannelWindowThreadSummary>> {
  final ({String channelId, bool personal}) args;

  _ChannelThreadSummariesNotifier(this.args);

  @override
  Map<String, ChannelWindowThreadSummary> build() {
    final provider = args.personal
        ? meMessagesProvider(args.channelId)
        : channelMessagesProvider(args.channelId);
    final messagesNotifier = ref.watch(provider.notifier);
    final remove = messagesNotifier.addSummaryListener(() {
      if (ref.mounted) {
        state = messagesNotifier.threadSummaries;
      }
    });
    ref.onDispose(remove);
    return messagesNotifier.threadSummaries;
  }
}

/// Separate notifying path for thread summaries so summary-only updates
/// (live 39005 recounts, overflow refresh settles, deletion-owner lookups)
/// redraw affected reply footers without republishing the timeline event list.
final channelThreadSummariesProvider = NotifierProvider.autoDispose
    .family<
      _ChannelThreadSummariesNotifier,
      Map<String, ChannelWindowThreadSummary>,
      ({String channelId, bool personal})
    >(_ChannelThreadSummariesNotifier.new);

typedef _ChannelTimeline = ({
  AsyncValue<List<NostrEvent>> messages,
  Map<String, ChannelWindowThreadSummary> summaries,
  bool relayHistoryReady,
  bool isShowingPreview,
  bool previewRefreshFailed,
});

final channelTimelineProjectionProvider = Provider.autoDispose
    .family<
      _ChannelTimeline,
      ({String channelId, bool personal, bool allowPreview})
    >((ref, args) {
      final provider = args.personal
          ? meMessagesProvider(args.channelId)
          : channelMessagesProvider(args.channelId);
      final relay = ref.watch(provider);
      final notifier = ref.read(provider.notifier);
      final relayHistoryReady = notifier.hasLoadedHistory;
      final error = relay.error;
      final preview =
          args.allowPreview &&
              !relayHistoryReady &&
              (error == null || !isRelayChannelAccessDenied(error))
          ? ref
                .watch(savedChannelPreviewProvider(args.channelId))
                .unwrapPrevious()
                .value
          : null;
      final current = relay.value ?? const <NostrEvent>[];
      final saved = preview?.events;
      final messages = switch (saved) {
        null => relay,
        _ when current.isEmpty => AsyncData(saved),
        _ => AsyncData(
          ({
            for (final event in saved) event.id: event,
            for (final event in current) event.id: event,
          }).values.toList()..sort(compareChannelTimelineEventsChronologically),
        ),
      };
      final liveSummaries = ref.watch(
        channelThreadSummariesProvider((
          channelId: args.channelId,
          personal: args.personal,
        )),
      );
      return (
        messages: messages,
        summaries: preview == null
            ? liveSummaries
            : {...preview.summaries, ...liveSummaries},
        relayHistoryReady: relayHistoryReady,
        isShowingPreview: preview != null,
        previewRefreshFailed: preview != null && notifier.historyRefreshFailed,
      );
    });
