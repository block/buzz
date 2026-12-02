part of '../activity_page.dart';

class _ScheduledList extends HookConsumerWidget {
  const _ScheduledList({
    required this.scrollController,
    required this.channelById,
    required this.onOpenDraft,
    required this.onOpenSent,
  });

  final ScrollController scrollController;
  final Map<String, Channel> channelById;
  final ValueChanged<ComposeDraft> onOpenDraft;
  final ValueChanged<ScheduledMessage> onOpenSent;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final capability = ref.watch(scheduledCapabilityProvider);
    final supported = ref.watch(canScheduleMessagesProvider);
    final queue = ref.watch(scheduledQueueProvider);
    final notifier = ref.read(scheduledQueueProvider.notifier);
    final relay = ref.watch(scheduledRelayProvider);
    final routeVisible = ModalRoute.of(context)?.isCurrent ?? true;
    useEffect(() {
      if (!routeVisible || !supported) return null;
      VoidCallback? release;
      var current = true;
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (current && context.mounted) release = notifier.show();
      });
      return () {
        current = false;
        release?.call();
      };
    }, [routeVisible, supported, relay]);

    bool current() =>
        context.mounted && identical(relay, ref.read(scheduledRelayProvider));
    final messenger = ScaffoldMessenger.maybeOf(context);

    void feedback(
      String text, {
      ToastKind kind = ToastKind.error,
      SnackBarAction? action,
    }) {
      if (!current()) return;
      if (action == null) {
        showBuzzToast(context, text, kind: kind);
        return;
      }
      messenger?.showFeedbackSnackBar(
        SnackBar(content: Text(text), action: action),
        kind: kind,
      );
    }

    Future<void> run(Future<void> Function() change, String success) async {
      try {
        await change();
        if (success.isNotEmpty) feedback(success, kind: ToastKind.success);
      } catch (error) {
        feedback(
          error is ScheduledFailure
              ? error.message
              : 'Couldn’t confirm this change. Retry the saved request in Scheduled.',
        );
      }
    }

    Future<bool> confirm(
      String title,
      String description,
      String label,
    ) async =>
        await showBuzzDialog<bool>(
          context: context,
          builder: (dialog) => AlertDialog(
            title: Text(title),
            content: Text(description),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(dialog).pop(false),
                child: const Text('Back'),
              ),
              FilledButton(
                onPressed: () => Navigator.of(dialog).pop(true),
                child: Text(label),
              ),
            ],
          ),
        ) ==
        true;

    Future<void> act(ScheduledMessage row, String action) async {
      if (action == 'edit') {
        await run(() async {
          checkScheduledDraftPayload(row.event);
          await ref.read(editScheduledMessageProvider)(context, row, relay);
        }, '');
        return;
      }
      if (action == 'time') {
        final seconds = await pickScheduledTime(
          context,
          now: relay.now,
          existing: row.time,
        );
        if (!current() || seconds == null) return;
        await run(
          () => notifier.update(row, seconds: seconds),
          'Send time changed',
        );
        return;
      }
      if (action == 'cancel') {
        if (await confirm(
              'Cancel schedule?',
              'This message will be removed from the queue.',
              'Cancel schedule',
            ) &&
            current()) {
          await run(() => notifier.cancel(row), 'Schedule cancelled');
        }
        return;
      }
      final parent = parseThreadReference(row.event.tags).parentId;
      final key = composeDraftKey(row.channelId, threadHeadId: parent);
      final draftStore = ref.read(composeDraftsProvider.notifier);
      final existing = draftStore.draftFor(key);
      if (existing != null) {
        feedback(
          'A draft already exists for this conversation.',
          action: SnackBarAction(
            label: 'Open draft',
            onPressed: () {
              if (current()) {
                messenger?.removeCurrentSnackBar();
                onOpenDraft(existing);
              }
            },
          ),
        );
        return;
      }
      if (await confirm(
            'Move to drafts?',
            'This cancels the scheduled send and saves the message as a draft on this device.',
            'Move to drafts',
          ) &&
          current()) {
        await run(() async {
          final draft = await ref.read(recoverScheduledDraftProvider)(
            ref,
            row,
            relay,
          );
          if (current()) await notifier.cancel(row, draft: draft);
        }, 'Moved to drafts');
      }
    }

    final messages = queue.messages ?? const <ScheduledMessage>[];
    final rows = [
      ...messages.where((row) => row.status != ScheduledStatus.sent),
      ...messages.where((row) => row.status == ScheduledStatus.sent),
    ];
    final pending = queue.pending;
    final busy = queue.writing;
    String destination(String channelId) =>
        channelById[channelId]?.displayLabel(currentPubkey: relay.pubkey) ??
        'Conversation unavailable';

    return ListView(
      controller: scrollController,
      padding: _activityScrollPadding(context),
      children: [
        if (capability.isLoading || queue.refreshing)
          const LinearProgressIndicator(
            semanticsLabel: 'Loading scheduled messages',
          ),
        if (queue.journalFailed)
          const ListTile(
            title: Text(
              'Couldn’t read saved scheduling changes on this device.',
            ),
          ),
        if (capability.hasError || queue.readFailed)
          ListTile(
            title: const Text('Couldn’t refresh scheduled messages.'),
            trailing: TextButton(
              onPressed: capability.hasError
                  ? () => ref.invalidate(scheduledCapabilityProvider)
                  : notifier.refresh,
              child: const Text('Retry'),
            ),
          ),
        if (queue.cacheOnly)
          const ListTile(title: Text('Showing saved scheduled messages')),
        if (capability.value == false)
          const ListTile(
            title: Text('This community does not support scheduling.'),
          ),
        for (final op in pending.values)
          ListTile(
            title: Text(
              op.event.content,
              maxLines: 2,
              overflow: TextOverflow.ellipsis,
            ),
            subtitle: Text(
              op.conflicted
                  ? 'Message changed on another device'
                  : op.refused
                  ? 'Change refused'
                  : op.cancelled
                  ? 'Cancelled · draft recovery pending'
                  : op.draft != null
                  ? 'Cancellation unconfirmed'
                  : op.action == 'cancel'
                  ? 'Cancellation unconfirmed'
                  : 'Scheduling unconfirmed',
            ),
            trailing: op.refused
                ? PopupMenuButton<String>(
                    tooltip: 'Recover saved message',
                    onSelected: (action) async {
                      if (action == 'copy') {
                        await Clipboard.setData(
                          ClipboardData(text: op.event.content),
                        );
                        feedback('Message copied', kind: ToastKind.success);
                      } else if (action == 'time') {
                        final time = await pickScheduledTime(
                          context,
                          now: relay.now,
                        );
                        if (time != null && current()) {
                          await run(
                            () => notifier.retryAt(op.id, time),
                            'Message scheduled',
                          );
                        }
                      } else {
                        await run(
                          () => notifier.dismissRefused(op.id),
                          'Saved change removed',
                        );
                      }
                    },
                    itemBuilder: (_) => [
                      if (op.mayChooseNewTime)
                        const PopupMenuItem(
                          value: 'time',
                          child: Text('Choose a new send time'),
                        ),
                      const PopupMenuItem(
                        value: 'copy',
                        child: Text('Copy message'),
                      ),
                      const PopupMenuItem(
                        value: 'dismiss',
                        child: Text('Dismiss'),
                      ),
                    ],
                  )
                : TextButton(
                    onPressed: busy
                        ? null
                        : () => run(
                            () => notifier.retry(op.id),
                            op.draft == null
                                ? 'Change confirmed'
                                : 'Moved to drafts',
                          ),
                    child: Text(op.cancelled ? 'Save draft' : 'Retry'),
                  ),
          ),
        if (supported &&
            queue.messages != null &&
            rows.isEmpty &&
            pending.isEmpty)
          const ListTile(title: Text('No scheduled messages')),
        for (final row in rows)
          ListTile(
            title: Text(destination(row.channelId)),
            subtitle: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  row.event.content,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                ),
                Text(
                  '${scheduledTimeLabel(context, row.time)} · '
                  '${switch (row.status) {
                    ScheduledStatus.scheduled => 'Scheduled',
                    ScheduledStatus.failed => 'Delivery failed',
                    ScheduledStatus.sent => 'Sent',
                  }}',
                ),
                if (row.error case final error?) Text(error),
              ],
            ),
            onTap:
                row.status == ScheduledStatus.sent &&
                    channelById.containsKey(row.channelId)
                ? () => onOpenSent(row)
                : null,
            trailing: row.status == ScheduledStatus.sent
                ? null
                : PopupMenuButton<String>(
                    tooltip: 'Scheduled message actions',
                    enabled: !busy && !pending.containsKey(row.id),
                    onSelected: (action) => unawaited(act(row, action)),
                    itemBuilder: (_) => const [
                      PopupMenuItem(value: 'edit', child: Text('Edit')),
                      PopupMenuItem(value: 'time', child: Text('Change time')),
                      PopupMenuItem(
                        value: 'move',
                        child: Text('Move to drafts'),
                      ),
                      PopupMenuItem(
                        value: 'cancel',
                        child: Text('Cancel schedule'),
                      ),
                    ],
                  ),
          ),
      ],
    );
  }
}
