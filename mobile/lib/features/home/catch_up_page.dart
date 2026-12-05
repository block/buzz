import 'dart:async';
import 'package:duo_kit/duo_kit.dart';
import '../../shared/widgets/duo_toolbar.dart';
import '../../shared/widgets/pause_when_hidden.dart';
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
import 'package:hooks_riverpod/misc.dart' show ProviderListenable;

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
import '../channels/typing_avatar_cluster.dart';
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
part 'catch_up_page/feed_card.dart';
part 'catch_up_page/motion.dart';

final _recapSpacing = TextStyle(
  letterSpacing: messageBodyTextStyle.letterSpacing,
);

class CatchUpPage extends HookConsumerWidget {
  const CatchUpPage({
    super.key,
    this.visible = true,
    this.fullWidth = false,
    this.communityName = '',
    this.communityIcon,
    this.communityRelay,
    this.communityAvatarKey,
    this.communityActions = const [],
    this.creationActions = const [],
  });
  final bool visible;
  final bool fullWidth;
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
    final viewer = ref.watch(myPubkeyProvider);
    final viewerName = ref.watch(
      userCacheProvider.select((profiles) => profiles[viewer]?.displayName),
    );
    final profile = ref.watch(profileProvider);
    final liveProfile = profile.asData;
    final name =
        (liveProfile == null ? viewerName : liveProfile.value?.displayName)
            ?.trim() ??
        '';
    final greeting = name.isEmpty
        ? 'Hey'
        : 'Hey, ${name.split(RegExp(r'\s+')).first}';
    // While hidden, hold what Home last showed instead of rebuilding for
    // each post that arrives, and catch up when it shows again.
    final (digest, total, ready, incomplete) = _useWhileVisible(ref, visible, (
      get,
    ) {
      final ready = get(catchUpCountReadyProvider);
      return (
        get(_feedLayoutProvider).rows,
        get(catchUpCountProvider),
        ready,
        !ready && get(catchUpIncompleteProvider),
      );
    });
    final dataPending =
        viewer != null && digest.isEmpty && !ready && !incomplete;
    final phraseIndex = useState(0);
    final hasShownLoader = useRef(false);
    if (dataPending && visible) hasShownLoader.value = true;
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
    final rowTitleStyle = messageBodyTextStyle.copyWith(
      fontSize: 16,
      height: 1.5,
      fontWeight: FontWeight.w400,
      color: context.colors.onSurface,
    );
    final displayed = feedPending ? const <_FeedRow>[] : digest;
    final sections = <String, List<_FeedRow>>{};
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
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    final jumpGeneration = useRef(0);
    Future<void> jumpToSection(List<_FeedRow> items) async {
      final generation = ++jumpGeneration.value;
      final id = items.first.id;
      double? lastOffset;
      while (context.mounted && generation == jumpGeneration.value) {
        final target = cardKeys[id]?.currentContext;
        if (target == null || !target.mounted) return;
        final box = target.findRenderObject();
        if (box is! RenderBox || !box.attached || !box.hasSize) return;
        final viewport = RenderAbstractViewport.of(box);
        final position = Scrollable.of(target).position;
        final goal = viewport
            .getOffsetToReveal(box, .18)
            .offset
            .clamp(position.minScrollExtent, position.maxScrollExtent);
        if ((goal - position.pixels).abs() < 1 ||
            lastOffset == position.pixels) {
          return;
        }
        lastOffset = position.pixels;
        await Scrollable.ensureVisible(
          target,
          alignment: .18,
          duration: reducedMotion
              ? Duration.zero
              : const Duration(milliseconds: 300),
          curve: Curves.easeOutCubic,
        );
        await WidgetsBinding.instance.endOfFrame;
      }
    }

    final theme = Theme.of(context);
    final dark = theme.brightness == Brightness.dark;
    final surfaces = utilitySurfaceThemeData(theme);
    final cardColor = dark
        ? utilitySheetThemeData(theme).scaffoldBackgroundColor
        : surfaces.colorScheme.surfaceContainerHighest;
    final controller = useScrollController(keepScrollOffset: false);
    final feedKey = useMemoized(GlobalKey.new);
    final fold = FoldGeometry.of(context);
    final strip = DuoToolbarScope.maybeStripOf(context) ?? fold.strip;
    final window =
        View.of(context).physicalSize / View.of(context).devicePixelRatio;
    final cover =
        defaultTargetPlatform == TargetPlatform.iOS &&
        strip != null &&
        isCompactDuoWindow(context) &&
        window.height > window.width;
    final camera = cover
        ? fold.occlusions
              .where(
                (rect) =>
                    strip.rect.overlaps(rect) &&
                    rect.width > 0 &&
                    (rect.width - rect.height).abs() < 1 &&
                    rect.center.dy < 100,
              )
              .firstOrNull
        : null;
    final navHeight = cover
        ? (camera?.top ?? 29.3)
        : frostedAppBarHeight(context);
    final heading = messageBodyTextStyle.copyWith(
      fontSize: 40,
      height: 1,
      fontWeight: FontWeight.w500,
      color: context.colors.onSurface,
    );
    final summaryLabel = rowTitleStyle.copyWith(fontWeight: FontWeight.w500);
    final cardShape = RoundedRectangleBorder(
      borderRadius: BorderRadius.circular(40),
    );
    final cards = useMemoized(() => <String, Widget>{}, [
      viewer,
      theme,
      ref.watch(relayConfigProvider).baseUrl,
    ]);
    cards.removeWhere((id, _) => !ids.contains(id));
    Widget buildCard(_FeedRow row) => cards.putIfAbsent(row.id, () {
      final anchor = cardKeys[row.id]!;
      final strokeColor = context.colors.surface;
      return _VisibleHomeValue<CatchUpEntry?>(
        key: ValueKey(('card', row.id)),
        initial: null,
        read: (ref) => ref
            .watch(
              _feedIndexProvider.select(
                (index) => _SelectedEntry(index[row.id]),
              ),
            )
            .entry,
        equals: (a, b) => _SelectedEntry(a) == _SelectedEntry(b),
        builder: (item) => _FeedCard(
          key: ValueKey(('card-body', row.id)),
          item: item,
          anchor: anchor,
          strokeColor: strokeColor,
          cardColor: cardColor,
        ),
      );
    });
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
    Widget summaryScaffold(Widget body) => FrostedScaffold(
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
                if (communityActions.isNotEmpty)
                  IosNavigationAction(
                    label: 'Community menu',
                    imageUrl: communityIcon,
                    avatarInitial: communityName.isEmpty
                        ? '?'
                        : communityName.characters.first.toUpperCase(),
                    children: communityActions.map(menuItem).toList(),
                  ),
                if (creationActions.isNotEmpty)
                  IosNavigationAction(
                    label: 'New',
                    symbol: 'plus',
                    children: creationActions.map(menuItem).toList(),
                  ),
              ],
        actions: [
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
          if (creationActions.isNotEmpty) ...[
            if (communityActions.isNotEmpty) const SizedBox(width: Grid.xs),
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
          ],
        ],
      ),
      body: body,
    );
    final intro = SliverLayoutBuilder(
      builder: (context, constraints) => SliverToBoxAdapter(
        child: Padding(
          padding: EdgeInsets.only(top: navHeight),
          child: ClipRect(
            child: _ScrollingIntro(
              scrollOffset: ordered.isEmpty ? 0 : constraints.scrollOffset,
              availableHeight: constraints.viewportMainAxisExtent - navHeight,
              child: _IntroSize(
                animate: !reducedMotion,
                child: Padding(
                  padding: EdgeInsets.fromLTRB(
                    Grid.sm,
                    cover ? 0 : Grid.sm,
                    Grid.sm,
                    caughtUp ? (fullWidth ? Grid.xxs : 0) : Grid.sm,
                  ),
                  child: _ScrollFade(
                    offset: ordered.isEmpty ? 0 : constraints.scrollOffset,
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
                                          color:
                                              context.colors.onSurfaceVariant,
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
                                              ? Text(headline, style: heading)
                                              : _UpdateHeadline(
                                                  text: headline,
                                                  style: heading,
                                                  hasUpdates: visible,
                                                  wipe: hasShownLoader.value,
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
                              crossAxisAlignment: CrossAxisAlignment.stretch,
                              children: [
                                const Divider(height: 1),
                                TextButton(
                                  style: TextButton.styleFrom(
                                    padding: EdgeInsets.zero,
                                    alignment: AlignmentDirectional.centerStart,
                                    minimumSize: const Size(0, 48),
                                  ),
                                  onPressed: () => jumpToSection(section.value),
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
                                      const Icon(Icons.chevron_right, size: 20),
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
    );
    final cardSlivers = <Widget>[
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
                          PauseWhenHidden(
                            child: Image.asset(
                              MediaQuery.disableAnimationsOf(context)
                                  ? 'assets/images/inbox-meditation-still.webp'
                                  : 'assets/images/inbox-meditation.webp',
                              width: imageSize,
                              height: imageSize,
                              excludeFromSemantics: true,
                            ),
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
    ];
    final feed = CustomScrollView(
      // Rotation swaps the wrapper; the key moves the feed with its scroll.
      key: feedKey,
      controller: controller,
      slivers: [intro, ...cardSlivers],
    );
    // The Duo rail carries the header's controls in every pose. One wrapper
    // for all of them keeps the feed and its scroll across folds.
    if ((defaultTargetPlatform == TargetPlatform.iOS && strip != null) ||
        fullWidth) {
      final themedFeed = dark ? feed : Theme(data: surfaces, child: feed);
      return _HomeVisibility(
        visible: visible,
        child: ColoredBox(
          color: dark
              ? theme.colorScheme.surface
              : surfaces.scaffoldBackgroundColor,
          child: CenteredConversationColumn(
            child: Builder(
              builder: (context) => Padding(
                padding: duoContentInsetsOf(context),
                child: themedFeed,
              ),
            ),
          ),
        ),
      );
    }
    return _HomeVisibility(visible: visible, child: summaryScaffold(feed));
  }
}

/// Watches through [read] while [visible]. Hidden, it returns the last value
/// it read, or a one-time snapshot on a hidden first mount, without watching
/// anything, so hidden Home does no work.
T _useWhileVisible<T>(
  WidgetRef ref,
  bool visible,
  T Function(R Function<R>(ProviderListenable<R> provider) get) read,
) {
  final held = useRef<(T,)?>(null);
  if (visible) {
    held.value = (read(ref.watch),);
  } else {
    held.value ??= (read(ref.read),);
  }
  return held.value!.$1;
}

class _HomeVisibility extends InheritedWidget {
  const _HomeVisibility({required this.visible, required super.child});
  final bool visible;
  static bool of(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<_HomeVisibility>()!.visible;
  @override
  bool updateShouldNotify(_HomeVisibility oldWidget) =>
      oldWidget.visible != visible;
}

/// Only this leaf watches visibility. Preserve the rendered child when
/// resubscribing delivers the same value as before the tab switch.
class _VisibleHomeValue<T> extends HookConsumerWidget {
  const _VisibleHomeValue({
    super.key,
    required this.read,
    required this.initial,
    required this.builder,
    this.equals,
    this.requireCurrentRoute = false,
  });
  final T Function(WidgetRef) read;
  final T initial;
  final Widget Function(T) builder;
  final bool Function(T, T)? equals;
  final bool requireCurrentRoute;
  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final latest = useRef<T>(initial);
    if (_HomeVisibility.of(context) &&
        (!requireCurrentRoute || ModalRoute.isCurrentOf(context) != false)) {
      final next = read(ref);
      if (!(equals?.call(latest.value, next) ?? (latest.value == next))) {
        latest.value = next;
      }
    }
    return useMemoized(() => builder(latest.value), [builder, latest.value]);
  }
}
