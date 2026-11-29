part of '../channel_detail_page.dart';

class _PreviewRefreshNotice extends StatelessWidget {
  const _PreviewRefreshNotice({required this.onRetry});

  final VoidCallback? onRetry;

  @override
  Widget build(BuildContext context) => ColoredBox(
    color: context.colors.surface,
    child: ConstrainedBox(
      constraints: const BoxConstraints(minHeight: kMinInteractiveDimension),
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: Grid.gutter),
        child: Row(
          children: [
            Expanded(
              child: Semantics(
                liveRegion: true,
                child: Text(
                  onRetry == null
                      ? 'Showing saved messages.'
                      : 'Showing saved messages. Refresh failed.',
                  style: context.textTheme.bodySmall,
                ),
              ),
            ),
            if (onRetry != null)
              TextButton(onPressed: onRetry, child: const Text('Retry')),
          ],
        ),
      ),
    ),
  );
}

class _ReadOnlyNotice extends HookConsumerWidget {
  final Channel channel;

  const _ReadOnlyNotice({required this.channel});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final isJoining = useState(false);
    // The relay accepted a join that this client could not confirm yet.
    final isUnconfirmed = useState(false);
    final place = channel.isForum ? 'forum' : 'channel';
    final isOpen = channel.visibility == 'open' && !channel.isArchived;
    // Joining a guest-join channel grants a role that cannot post, so it
    // offers no Join (as on desktop).
    final canJoin = isOpen && !channel.joinsAsGuest;

    Future<void> join() async {
      if (isJoining.value) return;
      isJoining.value = true;
      final actions = ref.read(channelActionsProvider);
      try {
        await (isUnconfirmed.value
            ? actions.recheckJoin(channel.id)
            : actions.joinChannel(channel.id));
      } on ChannelJoinUnconfirmed {
        if (context.mounted) isUnconfirmed.value = true;
      } catch (_) {
        if (context.mounted) {
          ScaffoldMessenger.of(context).showFeedbackSnackBar(
            SnackBar(content: Text('Couldn’t join $place. Try again.')),
            kind: ToastKind.error,
          );
        }
      } finally {
        if (context.mounted) isJoining.value = false;
      }
    }

    final message = channel.isArchived
        ? 'This $place is archived and read-only on mobile.'
        : isOpen && channel.joinsAsGuest
        ? 'This $place is read-only'
        : canJoin && isUnconfirmed.value
        ? 'Join sent, but not confirmed yet'
        : canJoin
        ? 'Join $place to send messages'
        : 'You’re previewing this $place';
    final buttonLabel = isJoining.value
        ? (isUnconfirmed.value ? 'Checking…' : 'Joining…')
        : (isUnconfirmed.value ? 'Check again' : 'Join');

    return Container(
      width: double.infinity,
      padding: EdgeInsets.only(
        left: Grid.gutter,
        right: Grid.gutter,
        top: Grid.xxs,
        bottom: MediaQuery.viewPaddingOf(context).bottom + Grid.xxs,
      ),
      decoration: BoxDecoration(
        border: Border(top: BorderSide(color: context.colors.outlineVariant)),
        color: context.colors.surface,
      ),
      child: Wrap(
        alignment: WrapAlignment.center,
        crossAxisAlignment: WrapCrossAlignment.center,
        spacing: Grid.xxs,
        runSpacing: Grid.half,
        children: [
          Text(
            message,
            style: context.textTheme.bodySmall?.copyWith(
              color: context.colors.onSurfaceVariant,
            ),
            textAlign: TextAlign.center,
          ),
          if (canJoin)
            FilledButton(
              key: const ValueKey('channel-join-button'),
              style: FilledButton.styleFrom(
                backgroundColor: context.colors.primary,
                foregroundColor: context.colors.onPrimary,
              ),
              onPressed: isJoining.value ? null : join,
              child: Text(buttonLabel),
            ),
        ],
      ),
    );
  }
}

class _HeaderEphemeralBadge extends StatelessWidget {
  final Channel channel;

  const _HeaderEphemeralBadge({required this.channel});

  @override
  Widget build(BuildContext context) {
    final display = ephemeralChannelDisplay(channel);
    if (display == null) return const SizedBox.shrink();

    return Tooltip(
      message: display.tooltipLabel,
      child: Icon(
        BuzzIcons.clockFading,
        key: const Key('chat-ephemeral-badge'),
        size: 16,
        color: context.colors.onSurfaceVariant,
      ),
    );
  }
}

class _MessageTimelineSkeleton extends StatelessWidget {
  final List<TimelineMessage> messages;
  final double appBarTitleContentHeight;

  const _MessageTimelineSkeleton({
    required this.messages,
    required this.appBarTitleContentHeight,
  });

  @override
  Widget build(BuildContext context) {
    return ListView.builder(
      scrollCacheExtent: const ScrollCacheExtent.pixels(0),
      reverse: true,
      physics: const NeverScrollableScrollPhysics(),
      padding: conversationSideInsets(context, messageTimelineGutter).copyWith(
        top:
            _conversationHeaderHeight(
              context,
              titleContentHeight: appBarTitleContentHeight,
            ) +
            Grid.xs,
        bottom: Grid.xs,
      ),
      itemBuilder: (_, index) => Padding(
        padding: const EdgeInsets.only(bottom: Grid.xs),
        child: _MessageSkeletonRow(
          index: index % 4,
          message: index < messages.length
              ? messages[messages.length - 1 - index]
              : null,
        ),
      ),
    );
  }
}

class _MessageSkeletonRow extends StatelessWidget {
  final int index;
  final TimelineMessage? message;

  const _MessageSkeletonRow({required this.index, this.message});

  @override
  Widget build(BuildContext context) {
    const authorWidths = <double>[112, 96, 128, 80];
    const lineWidths = <List<double>>[
      [280, 224],
      [272, 184],
      [232],
      [288, 216],
    ];
    final availableWidth = MediaQuery.sizeOf(context).width - 88;

    return Row(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        SkeletonBar(
          width: 36,
          height: 36,
          borderRadius: BorderRadius.circular(Radii.full),
        ),
        const SizedBox(width: Grid.xxs),
        Expanded(
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  SkeletonBar(width: authorWidths[index], height: 15),
                  const SizedBox(width: Grid.xxs),
                  const SkeletonBar(width: 40, height: 12),
                ],
              ),
              const SizedBox(height: Grid.half),
              if (message != null)
                MessageSkeletonBody(
                  content: message!.content,
                  tags: message!.tags,
                )
              else
                for (final width in lineWidths[index]) ...[
                  SkeletonBar(width: min(width, availableWidth), height: 16),
                  const SizedBox(height: Grid.half),
                ],
              const Row(
                children: [
                  SkeletonBar(width: 32, height: 16),
                  SizedBox(width: Grid.xs),
                  SkeletonBar(width: 32, height: 16),
                  SizedBox(width: Grid.xs),
                  SkeletonBar(width: 32, height: 16),
                ],
              ),
            ],
          ),
        ),
      ],
    );
  }
}

class _ForumConnectionSkeleton extends StatelessWidget {
  final SessionStatus status;

  const _ForumConnectionSkeleton({required this.status});

  @override
  Widget build(BuildContext context) {
    final semanticsLabel = switch (status) {
      SessionStatus.connecting => 'Connecting',
      SessionStatus.reconnecting => 'Reconnecting',
      SessionStatus.connected || SessionStatus.disconnected => 'Loading',
    };
    return Semantics(
      key: const Key('forum-connection-skeleton'),
      liveRegion: true,
      label: semanticsLabel,
      child: ExcludeSemantics(
        child: IgnorePointer(
          child: ExcludeFocus(
            child: ListView.builder(
              scrollCacheExtent: const ScrollCacheExtent.pixels(0),
              padding: EdgeInsets.zero,
              physics: const NeverScrollableScrollPhysics(),
              itemBuilder: (_, _) => Padding(
                padding: const EdgeInsets.only(bottom: Grid.xs),
                child: _ForumSkeletonCard(
                  shimmerEnabled: status != SessionStatus.disconnected,
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

class _ForumSkeletonCard extends StatelessWidget {
  final bool shimmerEnabled;

  const _ForumSkeletonCard({required this.shimmerEnabled});

  @override
  Widget build(BuildContext context) {
    return DecoratedBox(
      decoration: BoxDecoration(
        color: context.colors.surface,
        borderRadius: BorderRadius.circular(Radii.lg),
        border: Border.all(color: context.colors.outlineVariant),
      ),
      child: Padding(
        padding: const EdgeInsets.all(Grid.twelve),
        child: SkeletonShimmer(
          enabled: shimmerEnabled,
          child: const Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            mainAxisSize: MainAxisSize.min,
            children: [
              Row(
                children: [
                  SkeletonBar(
                    width: 28,
                    height: 28,
                    borderRadius: BorderRadius.all(Radius.circular(Radii.full)),
                  ),
                  SizedBox(width: Grid.xxs),
                  SkeletonBar(width: 112, height: 14),
                ],
              ),
              SizedBox(height: Grid.xxs),
              SkeletonBar(width: 240, height: 14),
            ],
          ),
        ),
      ),
    );
  }
}
