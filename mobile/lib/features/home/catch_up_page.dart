import 'dart:async';
import '../../shared/widgets/skeleton.dart';
import 'dart:ui' as ui;

import '../channels/message_content.dart';
import '../channels/message_actions.dart';
import '../channels/edit_authority.dart';
import '../channels/channels_provider.dart';
import '../channels/channel_messages_provider.dart';
import '../../shared/relay/thread_reference.dart';
import '../channels/message_mention_pill.dart';
import '../channels/channel_identity_names_provider.dart';
import '../../shared/mentions/mention_tags.dart';
import '../../shared/mentions/agent_identity_provider.dart';
import '../profile/user_profile_sheet.dart';
import '../channels/reaction_row.dart';
import '../channels/message_footer_layout.dart';
import '../channels/timeline_message.dart';
import 'dart:math' as math;
import 'package:flutter/gestures.dart';
import 'package:flutter/services.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import '../../shared/widgets/ios_message_create_button.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/widgets/android_expanding_menu_button.dart';
import '../../shared/community/community_avatar.dart';
import '../profile/profile_provider.dart';
import '../../shared/widgets/frosted_app_bar.dart';
import '../../shared/widgets/frosted_scaffold.dart';
import '../../shared/animated_avatar.dart';
import '../../shared/widgets/avatar_image.dart';
import '../../shared/widgets/preset_agent_avatar.dart';
import '../../shared/widgets/progressive_animated_avatar.dart';

import '../../shared/theme/theme.dart';
import '../../shared/theme/buzz_icons.dart';

import '../channels/channel_detail_page.dart';
import '../../shared/widgets/adaptive_conversation_pane.dart';
import 'catch_up_feed.dart';
import '../channels/date_formatters.dart';
import '../../shared/widgets/message_author_meta.dart';
import '../../shared/profile/user_profile.dart';
import '../../shared/relay/relay.dart';
import '../../shared/profile/user_cache_provider.dart';
import '../../shared/read_state/read_state_format.dart';
import '../../shared/read_state/read_state_provider.dart';
import '../activity/inbox_local_state_provider.dart';

part 'catch_up_page/cards.dart';
part 'catch_up_page/motion.dart';

final _recapSpacing = TextStyle(
  letterSpacing: messageBodyTextStyle.letterSpacing,
);

class CatchUpPage extends HookConsumerWidget {
  const CatchUpPage({
    super.key,
    this.visible = true,
    this.communityName = '',
    this.communityIcon,
    this.communityRelay,
    this.communityAvatarKey,
    this.communityActions = const [],
    this.creationActions = const [],
  });
  final bool visible;
  final String communityName;
  final String? communityIcon;
  final String? communityRelay;
  final GlobalKey? communityAvatarKey;
  final List<({String label, String symbol, VoidCallback onPressed})>
  communityActions;
  final List<({String label, String symbol, VoidCallback? onPressed})>
  creationActions;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final community = ref.watch(relayConfigProvider);
    final viewer = ref.watch(myPubkeyProvider);
    final entrance = useState<_ReactionEntrance?>(null);
    final selected = useState<String?>(null);
    useEffect(() {
      selected.value = null;
      entrance.value = null;
      return null;
    }, [community.baseUrl, viewer]);
    VoidCallback reactTo(String channelId, TimelineMessage message) => () {
      entrance.value = null;
      selected.value = message.id;
      addReactionPickerFor(
        context: context,
        message: message,
        onPicked: (emoji) {
          if (!context.mounted || MediaQuery.disableAnimationsOf(context)) {
            return;
          }
          final existing = ref.read(
            catchUpReactionsProvider((
              channelId: channelId,
              messageId: message.id,
            )),
          );
          if (!existing.any(
            (r) => r.emoji == emoji && r.reactedByCurrentUser,
          )) {
            entrance.value = (
              id: message.id,
              emoji: emoji,
              previous: existing,
              token: Object(),
            );
          }
        },
        onDismiss: () {
          if (context.mounted && selected.value == message.id) {
            selected.value = null;
          }
        },
        onAdded: (emoji) {
          if (!context.mounted) return;
          ref.invalidate(
            catchUpReactionHistoryProvider((
              channelId: channelId,
              messageId: message.id,
            )),
          );
        },
        onFailed: () {
          if (context.mounted && entrance.value?.id == message.id) {
            entrance.value = null;
          }
        },
      )();
    };
    Widget reactionBubble(
      String channelId,
      TimelineMessage message,
      Widget Function(double) child, {
      Widget Function(Widget)? wrapMessage,
      double avatarGutter = 0,
    }) => _ReactionBubble(
      loadReactions: visible,
      wrapMessage: wrapMessage,
      avatarGutter: avatarGutter,
      strokeColor: context.colors.surface,
      channelId: channelId,
      message: message,
      onReact: reactTo(channelId, message),
      onActions: () {
        final channel = ref.read(channelByIdProvider(channelId));
        final timeline = formatTimeline(
          ref.read(channelMessagesProvider(channelId)).value ?? [],
          currentPubkey: viewer,
        );
        final thread = parseThreadReference(message.tags);
        final reactions = ref.read(
          catchUpReactionsProvider((
            channelId: channelId,
            messageId: message.id,
          )),
        );
        final selectedMessage =
            timeline.where((m) => m.id == message.id).firstOrNull ??
            TimelineMessage(
              id: message.id,
              pubkey: message.pubkey,
              createdAt: message.createdAt,
              content: message.content,
              tags: message.tags,
              rootId: thread.rootId,
              parentId: thread.parentId,
              reactions: reactions,
              mentionPubkeys: mentionedPubkeysFromTags(message.tags).toList(),
            );
        showMessageActions(
          context: context,
          ref: ref,
          message: selectedMessage,
          channelId: channelId,
          canManageMessage: readCanManageMessage(
            ref,
            selectedMessage.pubkey,
            viewer,
          ),
          currentPubkey: viewer,
          isMember: channel?.isMember ?? false,
          isArchived: channel?.isArchived ?? false,
          reactions: reactions,
          allMessages: timeline.contains(selectedMessage)
              ? timeline
              : [...timeline, selectedMessage],
        );
      },
      selected: selected.value == message.id,
      onLanded: (completed) {
        if (context.mounted && entrance.value == completed) {
          entrance.value = null;
        }
      },
      entrance: entrance.value?.id == message.id ? entrance.value : null,
      child: child,
    );
    final profiles = ref.watch(userCacheProvider);
    final profile = ref.watch(profileProvider);
    final liveProfile = profile.asData;
    final name =
        (liveProfile == null
                ? profiles[viewer]?.displayName
                : liveProfile.value?.displayName)
            ?.trim() ??
        '';
    final greeting = name.isEmpty
        ? 'Hey'
        : 'Hey, ${name.split(RegExp(r'\s+')).first}';
    final digest = ref.watch(catchUpFeedProvider);
    final total = ref.watch(catchUpCountProvider);
    final ready = ref.watch(catchUpCountReadyProvider);
    final incomplete = !ready && ref.watch(catchUpIncompleteProvider);
    final dataPending =
        viewer != null && digest.isEmpty && !ready && !incomplete;
    final phraseIndex = useState(0);
    final hasShownLoader = useRef(false);
    if (dataPending) hasShownLoader.value = true;
    final sessionStatus = ref.watch(
      relaySessionProvider.select((s) => s.status),
    );
    final offline =
        sessionStatus == SessionStatus.disconnected ||
        sessionStatus == SessionStatus.reconnecting;
    final waitingForConnection = useState(false);
    useEffect(() {
      waitingForConnection.value = false;
      if (!offline || !visible) return null;
      final timer = Timer(
        const Duration(seconds: 3),
        () => waitingForConnection.value = true,
      );
      return timer.cancel;
    }, [offline, visible]);
    final feedPending = dataPending;
    useEffect(() {
      if (!dataPending || !visible || waitingForConnection.value) return null;
      final timer = Timer.periodic(const Duration(seconds: 3), (_) {
        phraseIndex.value =
            (phraseIndex.value + 1) % _LoadingGreeting.phrases.length;
      });
      return timer.cancel;
    }, [dataPending, visible, waitingForConnection.value]);
    final caughtUp = ready && total == 0 && digest.isEmpty;
    final hasShownCards = useRef(false);
    if (!feedPending && digest.isNotEmpty) hasShownCards.value = true;
    final headline = caughtUp
        ? 'You’re all caught up.'
        : 'You have $total ${total == 1 ? 'update' : 'updates'}.';
    Widget senderAvatar(String author, {double size = 64}) {
      final profile = profiles[author];
      final isAgent = profile?.ownerPubkey != null;
      final descriptor = parseAnimatedAvatarUrl(profile?.avatarUrl);
      final fallback = Center(
        child: Text(
          (profile?.label ?? shortPubkey(author)).characters.first,
          style: _recapSpacing.copyWith(fontSize: size * .4),
        ),
      );
      final poster = descriptor?.posterUrl ?? profile?.avatarUrl;
      if (usesInsetAgentArtwork(poster) || descriptor != null) {
        const inset = 2.0;
        final Widget artwork;
        if (usesInsetAgentArtwork(poster)) {
          artwork = PresetAgentAvatar(
            imageUrl: poster!,
            size: size - 2 * inset,
            artworkScale: 1,
            fallback: fallback,
          );
        } else if (MediaQuery.disableAnimationsOf(context)) {
          artwork = AvatarImageContent(imageUrl: poster, fallback: fallback);
        } else {
          artwork = ProgressiveAnimatedAvatar(
            descriptor: descriptor!,
            fallback: fallback,
            preferPosterThumbnail: false,
          );
        }
        return SizedBox.square(
          dimension: size,
          child: Padding(padding: const EdgeInsets.all(inset), child: artwork),
        );
      }
      return AvatarImage(
        imageUrl: profile?.avatarUrl,
        radius: size / 2,
        isAgent: isAgent,
        backgroundColor: context.controlSurface,
        fallback: fallback,
      );
    }

    final rowTitleStyle = messageBodyTextStyle.copyWith(
      fontSize: 16,
      height: 1.5,
      fontWeight: FontWeight.w400,
      color: context.colors.onSurface,
    );
    final displayed = feedPending ? const <CatchUpEntry>[] : digest;
    final sections = <String, List<CatchUpEntry>>{};
    for (final item in displayed.where((item) => item.section != 'Channels')) {
      (sections[item.section] ??= []).add(item);
    }
    final digestChannels = displayed
        .where((item) => item.section == 'Channels')
        .toList();
    if (digestChannels.isNotEmpty) sections['Channels'] = digestChannels;
    final ordered = sections.values.expand((items) => items).toList();
    final cardKeys = useMemoized(() => <String, GlobalKey>{});
    final ids = digest.map((item) => item.id).toSet();
    cardKeys.removeWhere((id, _) => !ids.contains(id));
    for (final id in ids) {
      cardKeys.putIfAbsent(id, GlobalKey.new);
    }
    void reveal(String id) {
      final target = cardKeys[id]?.currentContext;
      if (target == null) return;
      Scrollable.ensureVisible(
        target,
        alignment: .18,
        duration: MediaQuery.disableAnimationsOf(context)
            ? Duration.zero
            : const Duration(milliseconds: 300),
        curve: Curves.easeOutCubic,
      );
    }

    void jumpToSection(List<CatchUpEntry> items) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (context.mounted) reveal(items.first.id);
      });
      WidgetsBinding.instance.ensureVisualUpdate();
    }

    final theme = Theme.of(context);
    final dark = theme.brightness == Brightness.dark;
    final surfaces = utilitySurfaceThemeData(theme);
    final cardColor = dark
        ? utilitySheetThemeData(theme).scaffoldBackgroundColor
        : surfaces.colorScheme.surfaceContainerHighest;
    final controller = useScrollController(keepScrollOffset: false);
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    final navHeight = frostedAppBarHeight(context);
    final heading = messageBodyTextStyle.copyWith(
      fontSize: 40,
      height: 1,
      fontWeight: FontWeight.w500,
      color: context.colors.onSurface,
    );
    final summaryLabel = rowTitleStyle.copyWith(fontWeight: FontWeight.w500);
    void markRead(CatchUpEntry item) {
      if (!context.mounted ||
          ref.read(myPubkeyProvider) != viewer ||
          ref.read(relayConfigProvider).baseUrl != community.baseUrl) {
        return;
      }
      ref.read(inboxLocalStateProvider.notifier).clearUnread([
        item.id,
        ...item.marks.keys,
      ]);
      final source = item.id == 'source:${item.channel.id}';
      final groupedThread =
          item.kind == 'Threads' || item.id.startsWith('dm-thread:');
      final ordinaryRecap = source && !item.channel.isDm;
      String? frontier;
      if (ordinaryRecap) {
        final observed = ref
            .read(channelsProvider.notifier)
            .observedUnreadEventsByChannel[item.channel.id];
        // This marker covers ordinary posts only. Broadcast replies require
        // individual message marks even when shown in a channel recap.
        if (item.marks.keys.every(
          (id) => observed?[id]?.channelCatchUp == true,
        )) {
          frontier = activityContextKey(item.channel.id);
        }
      } else if (source) {
        frontier = item.channel.id;
      } else if (groupedThread) {
        frontier = threadContextKey(item.replyRootId);
      }
      final current = ref.read(catchUpFeedProvider);
      final overlapping = current
          .where(
            (entry) =>
                entry.channel.id == item.channel.id &&
                (ordinaryRecap
                    ? entry.id == item.id
                    : source ||
                          entry.replyRootId == item.replyRootId ||
                          entry.id == 'source:${entry.channel.id}'),
          )
          .expand((entry) => entry.marks.entries)
          .any(
            (mark) =>
                mark.value <= item.at && !item.marks.containsKey(mark.key),
          );
      if (frontier != null &&
          !overlapping &&
          ref.read(catchUpCountReadyProvider)) {
        ref
            .read(readStateProvider.notifier)
            .markContextRead(frontier, item.at, explicit: true);
        return;
      }
      for (final entry in item.marks.entries) {
        ref
            .read(readStateProvider.notifier)
            .markContextRead(
              msgContextKey(entry.key),
              entry.value,
              explicit: true,
            );
      }
    }

    void openMessage(CatchUpEntry item, {bool focusComposer = false}) {
      final pane = ConversationPaneScope.maybeOf(context);
      final compactThread =
          item.threadId != null &&
          !usesConversationPanes(
            context,
            windowSize: MediaQuery.sizeOf(context),
          );
      Widget destination(BuildContext _) => ChannelDetailPage(
        channel: item.channel,
        initialMessageId: item.messageId,
        focusComposer: focusComposer,
        initialThreadRootId: item.threadId,
        initialThreadRouteBehavior: compactThread || pane == null
            ? InitialThreadRouteBehavior.replaceCurrentRoute
            : InitialThreadRouteBehavior.push,
      );
      if (compactThread) {
        Navigator.of(
          context,
        ).push(MaterialPageRoute<void>(builder: destination));
      } else {
        openConversationPane(
          context,
          item.messageId,
          destination,
          reopen: true,
        );
      }
    }

    final cardShape = RoundedRectangleBorder(
      borderRadius: BorderRadius.circular(40),
    );
    Widget buildCard(CatchUpEntry item) {
      ref.read(userCacheProvider.notifier).requestLinked({
        item.author,
        ...item.channelMessages.map((event) => event.pubkey),
      });
      return KeyedSubtree(
        key: ValueKey(('card', item.id)),
        child: Semantics(
          key: cardKeys[item.id],
          customSemanticsActions: {
            const CustomSemanticsAction(label: 'Mark as read'): () =>
                markRead(item),
          },
          child: Padding(
            padding: const EdgeInsets.only(bottom: Grid.half),
            child: _MarkReadSwipe(
              id: item.id,
              onRead: () => markRead(item),
              child: Card(
                margin: EdgeInsets.zero,
                elevation: 0,
                color: cardColor,
                shape: cardShape,
                clipBehavior: Clip.antiAlias,
                child: GestureDetector(
                  behavior: HitTestBehavior.opaque,
                  onTap: () => openMessage(item),
                  child: Padding(
                    padding: const EdgeInsets.symmetric(
                      horizontal: Grid.sm,
                      vertical: Grid.md,
                    ),
                    child: _ChannelRecap(
                      exchange:
                          (item.section == 'Thread replies' ||
                              item.section == 'Channels' ||
                              (item.section == 'DMs' && item.threadId != null))
                          ? _ThreadExchange(
                              item: item,
                              avatar: (author) => senderAvatar(
                                author,
                                size: item.channelMessages.isNotEmpty
                                    ? messageAvatarSize
                                    : 64,
                              ),
                              reactionBubble: reactionBubble,
                            )
                          : null,
                      sender:
                          (item.section == 'Thread replies' ||
                              item.section == 'Channels' ||
                              (item.section == 'DMs' && item.threadId != null))
                          ? null
                          : senderAvatar(item.author),
                      senderTitle: item.section == 'Mentions'
                          ? profiles[item.author]?.label ??
                                shortPubkey(item.author)
                          : null,
                      source: item.source,
                      item: item,
                      reactionBubble: reactionBubble,
                      footer: _ReplyFooter(
                        onReact: reactTo(item.channel.id, _recapMessage(item)),
                        onReply: () => openMessage(item, focusComposer: true),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
        ),
      );
    }

    final content = Padding(
      padding: const EdgeInsets.fromLTRB(Grid.half, 0, Grid.half, 190),
      child: _LoadingTransition(
        child: Column(
          key: ValueKey(feedPending),
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (feedPending)
              for (final height in [312.0, 344.0])
                Padding(
                  padding: const EdgeInsets.only(bottom: Grid.half),
                  child: Card(
                    margin: EdgeInsets.zero,
                    color: cardColor,
                    shape: cardShape,
                    child: SizedBox(
                      height: height,
                      child: Padding(
                        padding: const EdgeInsets.all(24),
                        child: TickerMode(
                          enabled: visible && !waitingForConnection.value,
                          child: SkeletonShimmer(
                            child: Column(
                              crossAxisAlignment: CrossAxisAlignment.start,
                              children: [
                                const SkeletonBar(width: 110, height: 14),
                                const SizedBox(height: 24),
                                SkeletonBar(
                                  width: 60,
                                  height: 60,
                                  borderRadius: BorderRadius.circular(20),
                                ),
                                const SizedBox(height: 12),
                                const SkeletonBar(width: 164, height: 24),
                                const SizedBox(height: 16),
                                const Expanded(
                                  child: SkeletonBar(
                                    width: double.infinity,
                                    height: double.infinity,
                                    borderRadius: _messageBubbleCorners,
                                  ),
                                ),
                              ],
                            ),
                          ),
                        ),
                      ),
                    ),
                  ),
                ),
          ],
        ),
      ),
    );
    IosNavigationAction menuItem(
      ({String label, String symbol, VoidCallback? onPressed}) item,
    ) => IosNavigationAction(
      label: item.label,
      symbol: item.symbol,
      onPressed: item.onPressed,
    );
    final route = ModalRoute.of(context);
    final pushed = route?.isFirst == false;
    final messageMenuOpen = isMessageActionsSheetOpen(route);
    final sharedHeader = defaultTargetPlatform == TargetPlatform.iOS && !pushed;
    final androidButtonColor =
        defaultTargetPlatform == TargetPlatform.android && !dark
        ? Colors.white
        : null;
    return FrostedScaffold(
      useUtilitySurfaceTheme: !dark,
      backgroundColor: dark
          ? theme.colorScheme.surface
          : surfaces.scaffoldBackgroundColor,
      appBar: FrostedAppBar(
        nativeTitle: '',
        automaticallyImplyLeading: pushed,
        alignWithStatusRegion: sharedHeader,
        nativeLargeTitleWithActions: sharedHeader,
        horizontalInset: Grid.gutter,
        nativeActions: sharedHeader
            ? const []
            : [
                if (creationActions.isNotEmpty)
                  IosNavigationAction(
                    label: 'New',
                    symbol: 'plus',
                    children: creationActions.map(menuItem).toList(),
                  ),
                if (communityActions.isNotEmpty)
                  IosNavigationAction(
                    label: 'Community menu',
                    imageUrl: communityIcon,
                    avatarInitial: communityName.isEmpty
                        ? '?'
                        : communityName.characters.first.toUpperCase(),
                    children: communityActions.map(menuItem).toList(),
                  ),
              ],
        actions: [
          if (creationActions.isNotEmpty) ...[
            if (sharedHeader)
              IosMessageCreateButton(
                keepVisibleBehindSheet: messageMenuOpen,
                actions: creationActions,
                dividerBefore: const {3},
                accessibilityLabel: 'New',
                width: 44,
                height: 44,
                plain: false,
              )
            else
              AndroidExpandingMenuButton(
                backgroundColor: androidButtonColor,
                label: 'New',
                actions: creationActions,
                dividerBefore: const {3},
                width: 48,
                height: 48,
                trigger: const Icon(BuzzIcons.plus),
              ),
            const SizedBox(width: Grid.xs),
          ],
          if (sharedHeader && communityActions.isNotEmpty)
            IosMessageCreateButton(
              key: communityAvatarKey,
              keepVisibleBehindSheet: messageMenuOpen,
              actions: communityActions,
              avatarUrl: communityIcon,
              avatarInitial: communityName.isEmpty
                  ? '?'
                  : communityName.characters.first.toUpperCase(),
              accessibilityLabel: 'Community menu',
              width: 44,
              height: 44,
              plain: false,
            )
          else if (communityActions.isNotEmpty)
            AndroidExpandingMenuButton(
              backgroundColor: androidButtonColor,
              key: communityAvatarKey,
              label: 'Community menu',
              width: 48,
              height: 48,
              actions: communityActions,
              trigger: CommunityAvatar(
                name: communityName,
                relayUrl: communityRelay,
                size: 36,
              ),
            ),
        ],
      ),
      body: CustomScrollView(
        controller: controller,
        slivers: [
          SliverLayoutBuilder(
            builder: (context, constraints) => SliverToBoxAdapter(
              child: Padding(
                padding: EdgeInsets.only(top: navHeight),
                child: ClipRect(
                  child: _ScrollingIntro(
                    scrollOffset: ordered.isEmpty
                        ? 0
                        : constraints.scrollOffset,
                    availableHeight:
                        constraints.viewportMainAxisExtent - navHeight,
                    child: _IntroSize(
                      animate: !reducedMotion,
                      child: Padding(
                        padding: EdgeInsets.fromLTRB(
                          Grid.sm,
                          Grid.sm,
                          Grid.sm,
                          caughtUp ? 0 : Grid.sm,
                        ),
                        child: _ScrollFade(
                          offset: ordered.isEmpty
                              ? 0
                              : constraints.scrollOffset,
                          child: Column(
                            crossAxisAlignment: CrossAxisAlignment.start,
                            children: [
                              Semantics(
                                header: true,
                                child: _LoadingTransition(
                                  child: feedPending
                                      ? _LoadingGreeting(
                                          style: heading.copyWith(
                                            color: context.colors.primary,
                                          ),
                                          waitingForConnection:
                                              waitingForConnection.value,
                                          index: phraseIndex.value,
                                        )
                                      : Column(
                                          crossAxisAlignment:
                                              CrossAxisAlignment.start,
                                          children: [
                                            _UpdateHeadline(
                                              text: greeting,
                                              hasUpdates: visible,
                                              wipe: hasShownLoader.value,
                                              count: 0,
                                              style: heading.copyWith(
                                                color: context
                                                    .colors
                                                    .onSurfaceVariant,
                                              ),
                                            ),
                                            if (incomplete)
                                              Text(
                                                'Some updates couldn’t be loaded.',
                                                style: heading,
                                              )
                                            else if (total != null)
                                              _LoadingTransition(
                                                child: caughtUp
                                                    ? Text(
                                                        headline,
                                                        style: heading,
                                                      )
                                                    : _UpdateHeadline(
                                                        text: headline,
                                                        style: heading,
                                                        hasUpdates: visible,
                                                        wipe: hasShownLoader
                                                            .value,
                                                        count: total,
                                                      ),
                                              ),
                                          ],
                                        ),
                                ),
                              ),
                              if (!caughtUp) const SizedBox(height: Grid.md),
                              for (final section in sections.entries)
                                _FeedEntrance(
                                  key: ValueKey(('section', section.key)),
                                  child: Column(
                                    crossAxisAlignment:
                                        CrossAxisAlignment.stretch,
                                    children: [
                                      const Divider(height: 1),
                                      TextButton(
                                        style: TextButton.styleFrom(
                                          padding: EdgeInsets.zero,
                                          alignment:
                                              AlignmentDirectional.centerStart,
                                          minimumSize: const Size(0, 48),
                                        ),
                                        onPressed: () =>
                                            jumpToSection(section.value),
                                        child: Row(
                                          children: [
                                            Expanded(
                                              child: Text(
                                                _sectionCount(
                                                  section.key,
                                                  section.value.length,
                                                ),
                                                style: summaryLabel,
                                              ),
                                            ),
                                            const Icon(
                                              Icons.chevron_right,
                                              size: 20,
                                            ),
                                          ],
                                        ),
                                      ),
                                    ],
                                  ),
                                ),
                              if (sections.isNotEmpty)
                                const SizedBox(height: Grid.sm),
                              if (!feedPending && !caughtUp)
                                const SizedBox(height: Grid.xl),
                            ],
                          ),
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
          if (caughtUp)
            SliverLayoutBuilder(
              builder: (context, constraints) {
                const imageSize = 144.0;
                final gap = math.max(
                  0.0,
                  (constraints.viewportMainAxisExtent - imageSize) / 2 -
                      constraints.precedingScrollExtent,
                );
                return SliverToBoxAdapter(
                  child: Padding(
                    padding: const EdgeInsets.symmetric(horizontal: Grid.sm),
                    child: Column(
                      children: [
                        SizedBox(height: gap),
                        TweenAnimationBuilder<double>(
                          tween: Tween(
                            begin:
                                hasShownCards.value &&
                                    !MediaQuery.disableAnimationsOf(context)
                                ? 0.0
                                : 1.0,
                            end: 1,
                          ),
                          duration: _feedRevealDuration,
                          curve: Curves.easeInOutCubic,
                          builder: (context, value, child) => Opacity(
                            opacity: value,
                            child: Transform.scale(
                              scale: .9 + .1 * value,
                              child: child,
                            ),
                          ),
                          child: Column(
                            children: [
                              Image.asset(
                                MediaQuery.disableAnimationsOf(context)
                                    ? 'assets/images/inbox-meditation-still.webp'
                                    : 'assets/images/inbox-meditation.webp',
                                width: imageSize,
                                height: imageSize,
                                excludeFromSemantics: true,
                              ),
                              const SizedBox(height: Grid.xs),
                              Text(
                                'If anything needs you, it’ll show up here.',
                                style: theme.textTheme.bodyMedium?.copyWith(
                                  color: context.colors.onSurfaceVariant,
                                ),
                                textAlign: TextAlign.center,
                              ),
                            ],
                          ),
                        ),
                        SizedBox(height: navHeight),
                      ],
                    ),
                  ),
                );
              },
            )
          else if (feedPending)
            SliverToBoxAdapter(child: content)
          else ...[
            for (final section in sections.values) ...[
              // Keep one anchor per section so the summary can jump directly
              // to it even before the remaining cards have been laid out.
              SliverToBoxAdapter(
                child: Padding(
                  padding: const EdgeInsets.symmetric(horizontal: Grid.half),
                  child: buildCard(section.first),
                ),
              ),
              if (section.length > 1)
                SliverPadding(
                  padding: const EdgeInsets.symmetric(horizontal: Grid.half),
                  sliver: SliverList.builder(
                    itemCount: section.length - 1,
                    findChildIndexCallback: (key) {
                      final index = section.indexWhere(
                        (entry) => ValueKey(('card', entry.id)) == key,
                      );
                      return index < 1 ? null : index - 1;
                    },
                    itemBuilder: (_, index) => buildCard(section[index + 1]),
                  ),
                ),
            ],
            const SliverToBoxAdapter(child: SizedBox(height: 190)),
          ],
        ],
      ),
    );
  }
}
