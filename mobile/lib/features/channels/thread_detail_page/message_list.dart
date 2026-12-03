part of '../thread_detail_page.dart';

class _ThreadMessageList extends HookWidget {
  final DateHeaderScrollActivity dateScrollActivity;
  final double headHeight;
  final ValueChanged<double> onHeadHeightChanged;
  final LaidOutViewport viewport;
  final VoidCallback onUserScrollStart;
  final VoidCallback onUserScrollEnd;
  final bool visible;
  final ItemScrollController itemScrollController;
  final ItemPositionsListener itemPositionsListener;
  final double bottomInset;
  final List<TimelineMessage> replies;
  final List<TypingEntry> inlineTyping;
  final Set<String> knownAgents;
  final AsyncValue<List<NostrEvent>> relayReplyState;
  final bool showingSavedReplies;
  final Set<String> savedOnlyIds;
  final bool accessDenied;
  final VoidCallback onRetryReplies;
  final Map<String, DateTime> localSendAnimations;
  final Widget Function(Widget child) trackActiveScrollPosition;
  final bool headIsDeleted;
  final String headId;
  final TimelineMessage? head;
  final ValueNotifier<int?> stickyDayTimestamp;
  final Map<String, String> channelNames;
  final String channelId;
  final String? currentPubkey;
  final String? highlightedMessageId;
  final List<TimelineMessage> allMessages;
  final bool isMember;
  final bool isArchived;
  final FocusNode composerFocusNode;
  final VoidCallback? restoreComposerFocus;
  final Map<String, List<TimelineMessage>> childrenByParent;

  const _ThreadMessageList({
    required this.dateScrollActivity,
    required this.headHeight,
    required this.onHeadHeightChanged,
    required this.viewport,
    required this.onUserScrollStart,
    required this.onUserScrollEnd,
    required this.visible,
    required this.itemScrollController,
    required this.itemPositionsListener,
    required this.bottomInset,
    required this.replies,
    required this.inlineTyping,
    required this.knownAgents,
    required this.relayReplyState,
    required this.showingSavedReplies,
    required this.savedOnlyIds,
    required this.accessDenied,
    required this.onRetryReplies,
    required this.localSendAnimations,
    required this.trackActiveScrollPosition,
    required this.headIsDeleted,
    required this.headId,
    required this.head,
    required this.stickyDayTimestamp,
    required this.channelNames,
    required this.channelId,
    required this.currentPubkey,
    required this.highlightedMessageId,
    required this.allMessages,
    required this.isMember,
    required this.isArchived,
    required this.composerFocusNode,
    required this.restoreComposerFocus,
    required this.childrenByParent,
  });

  String get _replySummary {
    if (showingSavedReplies) {
      return relayReplyState.hasError && !relayReplyState.isLoading
          ? 'Showing saved replies. Refresh failed.'
          : 'Showing saved replies.';
    }
    if (!relayReplyState.hasValue && replies.isEmpty) {
      return relayReplyState.isLoading
          ? 'Loading replies…'
          : 'Couldn’t load replies';
    }
    final count =
        '${replies.length} ${replies.length == 1 ? 'reply' : 'replies'}';
    if (!relayReplyState.hasError) return count;
    return '$count · ${relayReplyState.isLoading ? 'Retrying…' : 'Couldn’t refresh'}';
  }

  Widget _buildHead(BuildContext context, List<TimelineMessage> liveMessages) =>
      _ThreadHeadLayout(
        onHeightChanged: onHeadHeightChanged,
        child: _buildHeadContent(context, liveMessages),
      );

  Widget _buildHeadContent(
    BuildContext context,
    List<TimelineMessage> liveMessages,
  ) {
    if (accessDenied) {
      return Padding(
        padding: const EdgeInsets.only(bottom: Grid.xs),
        child: Semantics(
          liveRegion: true,
          child: const Text('This thread is unavailable'),
        ),
      );
    }
    final head = this.head;
    return Padding(
      key: head == null || headIsDeleted
          ? null
          : ValueKey('thread-message-group-${head.id}'),
      padding: const EdgeInsets.only(bottom: Grid.xs),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          if (headIsDeleted)
            const Padding(
              key: ValueKey('thread-message-deleted'),
              padding: EdgeInsets.only(bottom: Grid.xs),
              child: Text('This message was deleted'),
            )
          else if (head == null)
            const Text('This message is unavailable')
          else ...[
            DayDivider(
              label: formatDayHeading(head.createdAt),
              dayTimestamp: head.createdAt,
              stickyDayTimestamp: stickyDayTimestamp,
              scrollVisible: dateScrollActivity,
            ),
            _ThreadMessage(
              message: head,
              startsDay: true,
              channelNames: channelNames,
              channelId: channelId,
              currentPubkey: currentPubkey,
              showAuthor: true,
              isHighlighted: head.id == highlightedMessageId,
              allMessages: liveMessages.any((message) => message.id == head.id)
                  ? liveMessages
                  : null,
              isMember: isMember,
              isArchived: isArchived,
              isThreadHead: true,
              composerFocusNode: composerFocusNode,
              restoreComposerFocus: restoreComposerFocus,
            ),
          ],
          Padding(
            padding: const EdgeInsets.symmetric(vertical: Grid.xxs),
            child: Row(
              children: [
                Flexible(
                  child: Semantics(
                    liveRegion: true,
                    child: Text(
                      _replySummary,
                      style: context.textTheme.labelMedium?.copyWith(
                        color: context.colors.onSurfaceVariant,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ),
                ),
                if (relayReplyState.hasError && !relayReplyState.isLoading)
                  IconButton(
                    key: const ValueKey('thread-replies-retry'),
                    onPressed: onRetryReplies,
                    tooltip: 'Retry',
                    icon: const Icon(BuzzIcons.refreshCcw, size: 16),
                  ),
                const SizedBox(width: Grid.xxs),
                Expanded(child: Divider(color: context.colors.outlineVariant)),
              ],
            ),
          ),
          if (replies.isEmpty && inlineTyping.isNotEmpty)
            InlineAgentTyping(
              channelId: channelId,
              entries: inlineTyping,
              knownAgents: knownAgents,
            ),
        ],
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final liveMessages = savedOnlyIds.isEmpty
        ? allMessages
        : allMessages
              .where((message) => !savedOnlyIds.contains(message.id))
              .toList();
    final headLink = useMemoized(LayerLink.new);
    final loadingHeadLink = useMemoized(LayerLink.new);
    final headScrollPosition = useRef<ScrollPosition?>(null);
    const headIndex = 0;
    final tailAnchorIndex = replies.length + 1;

    useIosScrollToTop(context, () {
      if (!itemScrollController.isAttached) return;
      onUserScrollStart();
      if (MediaQuery.disableAnimationsOf(context)) {
        itemScrollController.jumpTo(index: 0);
        onUserScrollEnd();
      } else {
        unawaited(
          itemScrollController
              .scrollTo(
                index: 0,
                duration: const Duration(milliseconds: 300),
                curve: Curves.easeOutCubic,
              )
              .whenComplete(() {
                if (context.mounted) onUserScrollEnd();
              }),
        );
      }
    });

    final content = LaidOutViewportReporter(
      viewport: viewport,
      child: KeyboardDismissOnDrag(
        onUserScrollStart: onUserScrollStart,
        onUserScrollEnd: onUserScrollEnd,
        child: ClipRect(
          child: LayoutBuilder(
            builder: (context, constraints) => Stack(
              fit: StackFit.expand,
              children: [
                Opacity(
                  key: const ValueKey('thread-initial-viewport-gate'),
                  opacity: visible ? 1 : 0,
                  child: IgnorePointer(
                    ignoring: !visible,
                    child: ScrollablePositionedList.builder(
                      key: const ValueKey('thread-message-list'),
                      itemScrollController: itemScrollController,
                      itemPositionsListener: itemPositionsListener,
                      // Top-anchored, head first, replies flowing down — matching
                      // desktop's thread panel. The old reversed list bottom-anchored
                      // the content, which jammed the head against the composer
                      // whenever a thread had only a handful of replies.
                      padding: EdgeInsets.only(
                        left: messageListHorizontalGutter,
                        right: messageListHorizontalGutter,
                        top: frostedAppBarHeight(context),
                        bottom: Grid.xs + bottomInset,
                      ),
                      // Head + replies + a stable zero-content tail target. The
                      // anchor lets Latest align the end directly rather than
                      // asking the final reply's leading edge to overshoot the
                      // viewport and rebound against the scroll extent.
                      itemCount: replies.length + 2,
                      itemBuilder: (context, index) {
                        if (index == tailAnchorIndex) {
                          return trackActiveScrollPosition(
                            const SizedBox(
                              key: ValueKey('thread-tail-anchor'),
                              height: 1,
                            ),
                          );
                        }
                        if (index == headIndex) {
                          return Builder(
                            builder: (headContext) {
                              headScrollPosition.value = Scrollable.of(
                                headContext,
                              ).position;
                              return trackActiveScrollPosition(
                                CompositedTransformTarget(
                                  link: headLink,
                                  child: SizedBox(height: headHeight),
                                ),
                              );
                            },
                          );
                        }

                        // Chronological list: index 1 = oldest reply.
                        final chronologicalIndex = index - 1;
                        final reply = replies[chronologicalIndex];
                        final previousReply = chronologicalIndex > 0
                            ? replies[chronologicalIndex - 1]
                            : null;
                        final previousMessage = previousReply ?? head;
                        final showDayDivider =
                            previousMessage == null ||
                            !isSameDay(
                              previousMessage.createdAt,
                              reply.createdAt,
                            );
                        final showAuthor =
                            reply.action != null ||
                            reply.hasAttachments ||
                            previousReply?.action != null ||
                            previousReply?.hasAttachments == true ||
                            previousReply == null ||
                            showDayDivider ||
                            previousReply.pubkey.toLowerCase() !=
                                reply.pubkey.toLowerCase() ||
                            (reply.createdAt - previousReply.createdAt) > 300;

                        final nextReply =
                            chronologicalIndex + 1 < replies.length
                            ? replies[chronologicalIndex + 1]
                            : null;
                        final showAvatar =
                            reply.action != null ||
                            reply.hasAttachments ||
                            nextReply?.action != null ||
                            nextReply?.hasAttachments == true ||
                            nextReply == null ||
                            !isSameDay(reply.createdAt, nextReply.createdAt) ||
                            nextReply.pubkey.toLowerCase() !=
                                reply.pubkey.toLowerCase() ||
                            nextReply.createdAt - reply.createdAt > 300;

                        // Check if this reply itself has children (nested thread).
                        final nestedChildren = savedOnlyIds.contains(reply.id)
                            ? null
                            : childrenByParent[reply.id]
                                  ?.where(
                                    (child) => !savedOnlyIds.contains(child.id),
                                  )
                                  .toList();
                        final nestedSummary =
                            nestedChildren != null && nestedChildren.isNotEmpty
                            ? _buildNestedSummary(reply.id, nestedChildren)
                            : null;

                        return trackActiveScrollPosition(
                          LocalMessageSendTransition(
                            messageId: reply.id,
                            channelId: channelId,
                            threadHeadId: headId,
                            key: ValueKey('thread-message-send-${reply.id}'),
                            animate: isRecentLocalMessageSendAnimation(
                              localSendAnimations,
                              reply.id,
                            ),
                            startOffsetFactor: showAuthor
                                ? localMessageSendTransitionAvatarStartOffset
                                : localMessageSendTransitionStartOffset,
                            child: Padding(
                              key: ValueKey('thread-message-group-${reply.id}'),
                              // Tail spacing comes from the list's own bottom padding now
                              // that the list runs top-down; the reversed list used to
                              // need it here because item 0 sat against the composer.
                              padding: EdgeInsets.zero,
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                children: [
                                  if (showDayDivider)
                                    DayDivider(
                                      label: formatDayHeading(reply.createdAt),
                                      dayTimestamp: reply.createdAt,
                                      stickyDayTimestamp: stickyDayTimestamp,
                                      scrollVisible: dateScrollActivity,
                                    ),
                                  _ThreadMessage(
                                    message: reply,
                                    showActionTimestamp:
                                        !(reply.action != null &&
                                            previousReply?.action != null &&
                                            reply.createdAt ~/ 60 ==
                                                previousReply!.createdAt ~/ 60),
                                    startsDay: showDayDivider,
                                    endsDay:
                                        nextReply != null &&
                                        !isSameDay(
                                          reply.createdAt,
                                          nextReply.createdAt,
                                        ),
                                    channelNames: channelNames,
                                    channelId: channelId,
                                    currentPubkey: currentPubkey,
                                    showAuthor: showAuthor,
                                    showAvatar: showAvatar,
                                    isHighlighted:
                                        reply.id == highlightedMessageId,
                                    allMessages: savedOnlyIds.contains(reply.id)
                                        ? null
                                        : liveMessages,
                                    isMember: isMember,
                                    isArchived: isArchived,
                                    composerFocusNode: composerFocusNode,
                                    restoreComposerFocus: restoreComposerFocus,
                                  ),
                                  if (nestedSummary != null)
                                    _NestedThreadSummaryRow(
                                      summary: nestedSummary,
                                      replyMessage: reply,
                                      allMessages: liveMessages,
                                      channelId: channelId,
                                      currentPubkey: currentPubkey,
                                      isMember: isMember,
                                      isArchived: isArchived,
                                    ),
                                  if (nextReply == null &&
                                      inlineTyping.isNotEmpty)
                                    InlineAgentTyping(
                                      channelId: channelId,
                                      entries: inlineTyping,
                                      knownAgents: knownAgents,
                                    ),
                                ],
                              ),
                            ),
                          ),
                        );
                      },
                    ),
                  ),
                ),
                // Keep one live head in a stable subtree. Only its paint position
                // follows the list, so media and reaction ownership never transfer.
                Positioned(
                  left: messageListHorizontalGutter,
                  right: messageListHorizontalGutter,
                  top: frostedAppBarHeight(context),
                  child: CompositedTransformTarget(
                    link: loadingHeadLink,
                    child: const SizedBox(),
                  ),
                ),
                Positioned(
                  left: messageListHorizontalGutter,
                  right: messageListHorizontalGutter,
                  top: 0,
                  child: CompositedTransformFollower(
                    link: visible ? headLink : loadingHeadLink,
                    showWhenUnlinked: false,
                    child: _ThreadHeadScrollInput(
                      enabled: visible,
                      onUserScrollStart: onUserScrollStart,
                      onUserScrollEnd: onUserScrollEnd,
                      scrollPosition: () => headScrollPosition.value,
                      positions: itemPositionsListener.itemPositions,
                      viewportTopEdge:
                          frostedAppBarHeight(context) / constraints.maxHeight,
                      child: ConstrainedBox(
                        constraints: BoxConstraints(
                          maxHeight: visible
                              ? double.infinity
                              : math.max(
                                  0,
                                  constraints.maxHeight -
                                      frostedAppBarHeight(context) -
                                      Grid.xs -
                                      bottomInset,
                                ),
                        ),
                        child: SingleChildScrollView(
                          key: const ValueKey('thread-initial-head'),
                          primary: false,
                          physics: visible
                              ? const NeverScrollableScrollPhysics()
                              : null,
                          child: _buildHead(context, liveMessages),
                        ),
                      ),
                    ),
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
    return NotificationListener<ScrollNotification>(
      onNotification: dateScrollActivity.onNotification,
      child: content,
    );
  }
}
