import 'dart:async';
import '../../shared/me/me_sync.dart';
import '../channels/bestie_transcription_control.dart';
import '../../shared/widgets/native_route_controls.dart';

import 'package:duo_kit/duo_kit.dart';

import '../../shared/widgets/adaptive_conversation_pane.dart';
import '../../shared/widgets/buzz_navigation_metrics.dart';
import '../../shared/widgets/duo_workspace_scaffold.dart';
import '../../shared/widgets/duo_toolbar.dart';
import '../../shared/widgets/ios_navigation_metrics.dart';
import '../../shared/widgets/android_expanding_menu_button.dart';

import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

import '../../shared/hosted/organization_environment.dart';
import '../../shared/theme/theme.dart';
import '../../shared/theme/buzz_icons.dart';
import '../../shared/community/community_membership_provider.dart';
import '../../shared/community/community_provider.dart';
import '../../shared/shortcuts/keyboard_shortcuts.dart';
import '../../shared/community/community_icon_provider.dart';
import '../../shared/community/community_avatar.dart';
import '../../shared/widgets/ios_message_create_button.dart';
import '../../shared/widgets/ios_glass_navigation_button.dart';
import '../../shared/widgets/bottom_up_page_route.dart';
import '../../shared/widgets/mobile_tab_footer_backdrop.dart';
import '../activity/activity_page.dart';
import '../activity/inbox_unread_provider.dart';
import '../channels/channels_page.dart';
import '../search/search_page.dart';
import 'catch_up_page.dart';
import 'home_screen_shortcut_host.dart';
import 'messages_navigation_bar.dart';
import '../../shared/widgets/covered_route_keyboard_insets.dart';

class HomePage extends HookConsumerWidget {
  const HomePage({
    required this.settingsPageBuilder,
    required this.onAgents,
    required this.openBestieConversation,
    this.communityInvitePageBuilder,
    this.mePageBuilder,
    this.backgroundHost,
    this.communityAppearancePageBuilder,
    super.key,
  });

  final WidgetBuilder settingsPageBuilder;
  final ValueChanged<BuildContext> onAgents;

  /// Opens the direct conversation with the Bestie, for the app shortcut.
  final Future<void> Function(BuildContext, WidgetRef, String pubkey)
  openBestieConversation;

  /// Builds a sliver inventory and publishes its two creation actions.
  final Widget Function(
    BuildContext,
    ValueNotifier<VoidCallback?>,
    ValueNotifier<VoidCallback?>,
  )?
  mePageBuilder;

  /// An invisible widget that serves background work while Home is up.
  final Widget? backgroundHost;
  final WidgetBuilder? communityInvitePageBuilder;
  final WidgetBuilder? communityAppearancePageBuilder;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final communityId = ref.watch(
      activeCommunityProvider.select((value) => value.value?.id),
    );
    final conversations = useMemoized(ConversationPaneController.new, [
      communityId,
    ]);
    useEffect(() => conversations.dispose, [conversations]);
    useListenable(conversations);
    final strip = FoldGeometry.of(context).strip;
    final wide = usesConversationPanes(context, strip: strip);
    final sidebarWidth =
        defaultTargetPlatform == TargetPlatform.iOS && strip != null
        ? duoMessagesListWidth
        : null;
    // A phone's tab bar spans the window. Side by side, it belongs to the
    // sidebar, so it never covers the conversation's composer.
    final ios = defaultTargetPlatform == TargetPlatform.iOS;
    final hasRail = ios && strip != null;
    final window = MediaQuery.sizeOf(context);
    final fullWidthHome =
        ios &&
        wide &&
        window.width > window.height &&
        (strip != null || bookDivisionOf(context) != null);

    final communitySurfaceProgress = useState(0.0);
    final voiceScope = ref.watch(meSyncProvider);
    final selectedTab = useState(
      !ios && strip != null && !wide ? MobileTab.messages : MobileTab.home,
    );
    final revealMessagesOnOpen = useRef(false);
    revealMessagesOnOpen.value = hasRail || fullWidthHome;
    // A phone shows a chat opened from Home over it. One opened in Messages
    // stays behind Home, including after rotating the open Duo to portrait.
    final openedOnHome = useRef(false);
    useEffect(() {
      conversations.onOpen = () {
        if (revealMessagesOnOpen.value) selectedTab.value = MobileTab.messages;
        openedOnHome.value = selectedTab.value == MobileTab.home;
      };
      return () => conversations.onOpen = null;
    }, [conversations]);
    // Rotating the open Duo into the rail moves a chat opened over Home to
    // Messages, where landscape opens it, instead of hiding it behind Home.
    final revealsMessages = revealMessagesOnOpen.value;
    useEffect(() {
      if (!revealsMessages || !openedOnHome.value) return null;
      openedOnHome.value = false;
      if (conversations.selectedId == null) return null;
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (context.mounted) selectedTab.value = MobileTab.messages;
      });
      return null;
    }, [revealsMessages]);
    final homeSelected =
        selectedTab.value == MobileTab.home && (ios || strip == null || wide);
    final expandHome =
        homeSelected &&
        (fullWidthHome ||
            hasRail ||
            (!wide && conversations.selectedId != null && !openedOnHome.value));
    final showWorkspaceNavigation =
        expandHome || wide || conversations.selectedId == null;
    final phoneNavigation = strip == null && !wide && showWorkspaceNavigation;
    final homeCommunityAvatar = useMemoized(GlobalKey.new);
    final messagesLayout = useRef<(double, double, EdgeInsets)?>(null);
    // Read by the memoized Messages page, which a tab switch doesn't rebuild.
    final homeShown = useRef(homeSelected)..value = homeSelected;
    final communitySwitcher = useValueNotifier<VoidCallback?>(null);
    final hasUnreadInbox = ref.watch(inboxHasUnreadProvider);
    final inboxLabel = hasUnreadInbox ? 'Activity, unread items' : 'Activity';
    final newChat = useValueNotifier<VoidCallback?>(null);
    final newWorkspace = useValueNotifier<VoidCallback?>(null);
    final newChannel = useValueNotifier<VoidCallback?>(null);
    final newDm = useValueNotifier<VoidCallback?>(null);
    final conversationStepper = useMemoized(ConversationStepperSlot.new, [
      communityId,
    ]);
    useListenable(newChat);
    useListenable(newWorkspace);
    useListenable(newChannel);
    useListenable(newDm);
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    void openSearch() => Navigator.of(context).push(
      BottomUpPageRoute<void>(
        builder: (_) => CoveredRouteKeyboardInsets(
          child: AdaptiveConversationDestination(
            preferredListWidth: sidebarWidth,
            listToolbarSlots: 1,
            child: const SearchPage(),
          ),
        ),
        reducedMotion: reducedMotion,
      ),
    );
    void openSettings() => Navigator.of(
      context,
    ).push(MaterialPageRoute<void>(builder: settingsPageBuilder));
    final community = ref.watch(activeCommunityProvider).unwrapPrevious().value;
    final communityName = community?.name.trim() ?? '';
    final communityIcon = community == null
        ? null
        : ref.watch(communityIconPresentationProvider(community.relayUrl));
    final role = ref.watch(currentCommunityRoleProvider).unwrapPrevious();
    final canInvite = role.hasError || canManageCommunityInvites(role.value);
    void openPage(WidgetBuilder builder) =>
        Navigator.of(context).push(MaterialPageRoute<void>(builder: builder));

    void openInbox() => Navigator.of(context).push(
      BottomUpPageRoute<void>(
        builder: (_) => AdaptiveConversationDestination(
          preferredListWidth: sidebarWidth,
          listToolbarSlots: 1,
          child: const ActivityPage(),
        ),
        reducedMotion: reducedMotion,
      ),
    );
    List<({String label, String symbol, VoidCallback onPressed})>
    communityActions(VoidCallback openSwitcher) => [
      // An internal build reaches only its organization's community.
      if (!OrganizationEnvironment.enabled)
        (
          label: 'Switch community',
          symbol: 'arrow.left.arrow.right',
          onPressed: openSwitcher,
        ),
      if (canInvite && communityInvitePageBuilder != null)
        (
          label: 'Invite',
          symbol: 'person.badge.plus',
          onPressed: () => openPage(communityInvitePageBuilder!),
        ),
      (label: 'Agents', symbol: 'agent', onPressed: () => onAgents(context)),
      if (communityAppearancePageBuilder != null)
        (
          label: 'Appearance',
          symbol: 'circle.lefthalf.filled',
          onPressed: () => openPage(communityAppearancePageBuilder!),
        ),
      (label: 'Settings', symbol: 'gearshape', onPressed: openSettings),
    ];
    final creationActions = [
      (label: 'New chat', symbol: 'message.circle', onPressed: newChat.value),
      (label: 'New channel', symbol: 'number', onPressed: newChannel.value),
      (label: 'New DM', symbol: 'person.circle', onPressed: newDm.value),
      (label: 'New workspace', symbol: 'folder', onPressed: newWorkspace.value),
    ];
    Widget catchUp(BuildContext _, {bool visible = true}) => CatchUpPage(
      key: ValueKey(communityId),
      visible: visible,
      fullWidth: fullWidthHome,
      creationActions: hasRail ? const [] : creationActions,
      communityName: communityName,
      communityIcon: communityIcon,
      communityRelay: community?.relayUrl,
      communityAvatarKey: !ios && strip != null && !wide
          ? null
          : homeCommunityAvatar,
      // The rail owns this menu, and a folded Android Duo pushes Home over
      // Messages, whose header owns it.
      communityActions: hasRail || (strip != null && !wide)
          ? const []
          : communityActions(() => communitySwitcher.value?.call()),
    );
    Widget activityButton() => _NativeControlsGate(
      builder: (_, nativeControlsVisible) =>
          defaultTargetPlatform == TargetPlatform.iOS && !nativeControlsVisible
          ? const SizedBox.square(dimension: buzzNavigationActionSize)
          : Stack(
              alignment: Alignment.center,
              children: [
                defaultTargetPlatform == TargetPlatform.iOS
                    ? IosGlassNavigationButton(
                        icon: IosGlassNavigationIcon.bell,
                        semanticLabel: inboxLabel,
                        width: buzzNavigationActionSize,
                        height: buzzNavigationActionSize,
                        controlSize: buzzNavigationActionSize,
                        foregroundColor: context.colors.onSurface,
                        onPressed: openInbox,
                      )
                    : IconButton.filledTonal(
                        tooltip: inboxLabel,
                        style: IconButton.styleFrom(
                          side: context.navigationControlStroke,
                          shape: const CircleBorder(),
                          backgroundColor:
                              context.colors.surfaceContainerHighest,
                          foregroundColor: context.colors.onSurface,
                          minimumSize: const Size.square(48),
                        ),
                        icon: const Icon(BuzzIcons.bell),
                        onPressed: openInbox,
                      ),
                Positioned.fill(
                  child: IgnorePointer(
                    child: ExcludeSemantics(
                      child: Center(
                        child: AnimatedOpacity(
                          opacity: hasUnreadInbox ? 1 : 0,
                          duration: reducedMotion
                              ? Duration.zero
                              : const Duration(milliseconds: 150),
                          curve: Curves.easeOut,
                          child: SizedBox.square(
                            key: const Key('home-inbox-badge'),
                            dimension: 24,
                            child: Stack(
                              clipBehavior: Clip.none,
                              children: [
                                Positioned(
                                  top: 0,
                                  right: 2,
                                  child: Container(
                                    key: const Key('home-inbox-dot'),
                                    width: 10,
                                    height: 10,
                                    decoration: BoxDecoration(
                                      shape: BoxShape.circle,
                                      color: context.colors.primary,
                                      border: Border.all(
                                        color:
                                            defaultTargetPlatform ==
                                                TargetPlatform.android
                                            ? context
                                                  .colors
                                                  .surfaceContainerHighest
                                            : context.controlSurface,
                                        width: 2,
                                      ),
                                    ),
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
    );
    Widget buildMessages() {
      final solo = mePageBuilder?.call(context, newChat, newWorkspace);
      return ChannelsPage(
        onSearch: openSearch,
        settingsPageBuilder: settingsPageBuilder,
        communitySwitcherAction: communitySwitcher,
        // Land on Home's avatar only while Home is showing. A folded Duo
        // measures the Messages header menu below; Messages elsewhere has
        // no community avatar, so its landing waits for the list instead.
        communityAvatarDestination: () =>
            homeShown.value ? homeCommunityAvatar : null,
        messagesActionsBuilder: (openSwitcher, avatarKey) {
          if (hasRail) return [];
          return [
            activityButton(),
            if (strip == null || wide) ...[
              const SizedBox(width: Grid.xs),
              if (defaultTargetPlatform == TargetPlatform.iOS)
                IosMessageCreateButton(
                  key: const ValueKey('messages-header-new'),
                  actions: creationActions,
                  dividerBefore: const {3},
                  accessibilityLabel: 'New',
                  width: buzzNavigationActionSize,
                  height: buzzNavigationActionSize,
                  plain: false,
                )
              else
                AndroidExpandingMenuButton(
                  actions: creationActions,
                  dividerBefore: const {3},
                  width: 48,
                  height: 48,
                  trigger: const Icon(BuzzIcons.plus),
                  blurBackground: true,
                ),
            ] else ...[
              // Home isn't a tab here, and the list's Home row is missing
              // while the list fails to load, so keep Settings and
              // community switching in the header.
              const SizedBox(width: Grid.xs),
              SizedBox(
                key: avatarKey,
                child: defaultTargetPlatform == TargetPlatform.iOS
                    ? IosMessageCreateButton(
                        actions: communityActions(openSwitcher),
                        dividerBefore: OrganizationEnvironment.enabled
                            ? const {}
                            : const {1},
                        icon: 'more',
                        avatarUrl: communityIcon,
                        avatarInitial: communityName.isEmpty
                            ? '?'
                            : communityName.characters.first.toUpperCase(),
                        accessibilityLabel: 'Community menu',
                        width: buzzNavigationActionSize,
                        height: buzzNavigationActionSize,
                        plain: false,
                      )
                    : AndroidExpandingMenuButton(
                        label: 'Community menu',
                        backgroundColor: context.colors.surfaceContainerHighest,
                        actions: communityActions(openSwitcher),
                        dividerBefore: OrganizationEnvironment.enabled
                            ? const {}
                            : const {1},
                        width: 48,
                        height: 48,
                        trigger: CommunityAvatar(
                          name: communityName,
                          relayUrl: community?.relayUrl,
                          size: 36,
                        ),
                      ),
              ),
            ],
          ];
        },
        soloSliver: !ios && strip != null && !wide
            ? SliverMainAxisGroup(
                slivers: [
                  SliverToBoxAdapter(
                    child: ListTile(
                      leading: const Icon(BuzzIcons.house300),
                      title: const Text('Home'),
                      onTap: () => openPage(catchUp),
                    ),
                  ),
                  ?solo,
                ],
              )
            : solo,
        newChannelAction: newChannel,
        newDmAction: newDm,
        conversationStepper: conversationStepper,
        communityInvitePageBuilder: communityInvitePageBuilder,
        communityAppearancePageBuilder: communityAppearancePageBuilder,
        onSettingsTransitionProgress: (progress) {
          communitySurfaceProgress.value = progress;
        },
      );
    }

    final messages = useMemoized(buildMessages, [
      this,
      community,
      communityIcon,
      canInvite,
      wide,
      strip,
      hasRail,
      hasUnreadInbox,
      reducedMotion,
      Theme.of(context),
      newChat.value,
      newWorkspace.value,
      newDm.value,
      newChannel.value,
    ]);
    final destinations = IndexedStack(
      index: homeSelected ? 1 : 0,
      children: [
        PauseWhenCovered(
          enabled: !homeSelected,
          // Hidden behind expanded Home, Messages keeps its split width and
          // rail insets instead of laying out again at the window's.
          child: LayoutBuilder(
            builder: (context, constraints) {
              final media = MediaQuery.sizeOf(context).width;
              final pane = DuoToolbarScope.maybeOf(context);
              final insets = pane?.contentInsets ?? EdgeInsets.zero;
              if (!expandHome) {
                messagesLayout.value = (constraints.maxWidth, media, insets);
              }
              final (width, mediaWidth, heldInsets) =
                  messagesLayout.value ?? (constraints.maxWidth, media, insets);
              return OverflowBox(
                alignment: Alignment.centerLeft,
                minWidth: width,
                maxWidth: width,
                child: MediaQueryOverride(
                  transform: (media) =>
                      media.copyWith(size: Size(mediaWidth, media.size.height)),
                  child: pane == null
                      ? messages
                      : DuoToolbarScope(
                          strip: pane.strip,
                          active: pane.active,
                          contentInsets: heldInsets,
                          leadingSlots: pane.leadingSlots,
                          child: messages,
                        ),
                ),
              );
            },
          ),
        ),
        if (!ios && strip != null && !wide)
          const SizedBox.shrink()
        else
          // A cover pauses each tab only while it shows, so the hidden one's
          // consumers don't rebuild on every conversation open and close.
          PauseWhenCovered(
            enabled: homeSelected,
            // Home has no text field, so it ignores the keyboard instead of
            // rebuilding on every keyboard frame. Rotation still applies.
            child: MediaQueryOverride(
              transform: (media) => media.copyWith(
                viewInsets: EdgeInsets.zero,
                padding: media.viewPadding,
              ),
              // Folding keeps the same wrapper, so the feed keeps its scroll.
              child: OverflowBox(
                minWidth: fullWidthHome ? window.width : null,
                maxWidth: fullWidthHome ? window.width : null,
                child: catchUp(
                  context,
                  visible: homeSelected && showWorkspaceNavigation,
                ),
              ),
            ),
          ),
      ],
    );
    final bottom = mobileTabBarBottom(context);
    Widget navigationBar(Axis axis) => MessagesNavigationBar(
      axis: axis,
      selectedTab: homeSelected ? MobileTab.home : MobileTab.messages,
      selectTab: (selected) {
        selectedTab.value = selected;
      },
    );
    final workspace = DuoWorkspaceScaffold(
      navigationBuilder: (context, placement) => _NativeControlsGate(
        builder: (railContext, visible) {
          if (!hasRail ||
              !showWorkspaceNavigation ||
              !visible ||
              communitySurfaceProgress.value != 0) {
            return const SizedBox.shrink();
          }
          final anchor = duoRailAnchor(
            window,
            strip,
            IosNavigationMetrics.of(context),
          );
          return Transform.translate(
            offset: Offset(anchor.dx - strip.rect.center.dx, 0),
            child: Padding(
              padding: EdgeInsets.only(
                top: anchor.dy - strip.rect.top,
                // The workspace gives the rail the home indicator's inset too.
                bottom: MediaQuery.paddingOf(railContext).bottom + Grid.xs,
              ),
              // A short window scrolls the rail rather than clipping its tabs.
              child: CustomScrollView(
                primary: false,
                physics: const ClampingScrollPhysics(),
                slivers: [
                  SliverFillRemaining(
                    hasScrollBody: false,
                    child: Column(
                      children: [
                        if (homeSelected)
                          IosMessageCreateButton(
                            key: homeCommunityAvatar,
                            actions: communityActions(
                              () => communitySwitcher.value?.call(),
                            ),
                            avatarUrl: communityIcon,
                            avatarInitial: communityName.isEmpty
                                ? '?'
                                : communityName.characters.first.toUpperCase(),
                            accessibilityLabel: 'Community menu',
                            width: 44,
                            height: 44,
                            plain: false,
                          )
                        else
                          activityButton(),
                        const SizedBox(height: Grid.xs),
                        IosMessageCreateButton(
                          actions: creationActions,
                          dividerBefore: const {3},
                          accessibilityLabel: 'New',
                          width: 44,
                          height: 44,
                          plain: false,
                        ),
                        const Spacer(),
                        navigationBar(Axis.vertical),
                      ],
                    ),
                  ),
                ],
              ),
            ),
          );
        },
      ),
      body: Scaffold(
        resizeToAvoidBottomInset: false,
        extendBody: true,
        bottomNavigationBar: phoneNavigation
            ? Padding(
                padding: EdgeInsets.only(bottom: bottom),
                child: SizedBox(
                  height: mobileTabBarHeight,
                  child: _NativeControlsGate(
                    builder: (_, nativeControlsVisible) =>
                        (defaultTargetPlatform != TargetPlatform.iOS ||
                            nativeControlsVisible)
                        ? Center(child: navigationBar(Axis.horizontal))
                        : const SizedBox.shrink(),
                  ),
                ),
              )
            : null,
        body: Stack(
          children: [
            if (defaultTargetPlatform == TargetPlatform.iOS)
              ConversationPaneScope(
                controller: conversations,
                child: HomeScreenShortcutHost(
                  newChat: newChat,
                  newDm: newDm,
                  onAgents: onAgents,
                  openBestieConversation: openBestieConversation,
                ),
              ),
            ?backgroundHost,
            MediaQueryOverride(
              transform: (media) => media.copyWith(
                padding: media.padding.copyWith(
                  bottom:
                      media.padding.bottom +
                      (phoneNavigation
                          ? mobileTabBarHeight + mobileTabBarBottomGap
                          : 0),
                ),
                viewPadding: media.viewPadding.copyWith(
                  bottom:
                      media.viewPadding.bottom +
                      (phoneNavigation
                          ? mobileTabBarHeight + mobileTabBarBottomGap
                          : 0),
                ),
              ),
              child: Opacity(
                key: const Key('home-community-surface-visibility'),
                // The switcher uses a transparent route for its avatar flight.
                // Keep Home laid out, but do not paint it through UIKit glass.
                opacity: communitySurfaceProgress.value == 0 ? 1 : 0,
                child: AdaptiveConversationPane(
                  controller: conversations,
                  pauseCoveredList: false,
                  strip: strip,
                  preferredListWidth: sidebarWidth,
                  expandList: expandHome,
                  listToolbarSlots: hasRail && wide ? 2 : 0,
                  emptyContent: strip == null
                      ? null
                      : Image.asset(
                          'assets/images/buzz-icon.png',
                          width: 80,
                          color: Theme.of(context).colorScheme.onSurfaceVariant,
                          colorBlendMode: BlendMode.srcIn,
                          semanticLabel: 'Buzz',
                        ),
                  // One wrapper at every width keeps the list mounted, and
                  // its scroll position, when a resize crosses the breakpoint.
                  list: Builder(
                    builder: (paneContext) {
                      final insets =
                          DuoToolbarScope.maybeOf(paneContext)?.contentInsets ??
                          EdgeInsets.zero;
                      final footer = wide && !hasRail
                          ? mobileTabBarHeight + mobileTabBarBottomGap
                          : 0.0;
                      return Stack(
                        fit: StackFit.expand,
                        children: [
                          // A leaf reads the pane's MediaQuery, so the bar
                          // below doesn't rebuild on each keyboard frame.
                          MediaQueryOverride(
                            transform: (paneMedia) => paneMedia.copyWith(
                              padding: paneMedia.padding.copyWith(
                                bottom: paneMedia.padding.bottom + footer,
                              ),
                              viewPadding: paneMedia.viewPadding.copyWith(
                                bottom: paneMedia.viewPadding.bottom + footer,
                              ),
                            ),
                            child: destinations,
                          ),
                          if ((wide && !hasRail) || phoneNavigation)
                            Positioned(
                              left: 0,
                              right: 0,
                              bottom: 0,
                              child: IgnorePointer(
                                child: MobileTabFooterBackdrop(
                                  height: mobileTabFooterBackdropHeight(
                                    context,
                                  ),
                                  tint: paneContext.controlSurface,
                                ),
                              ),
                            ),
                          if (voiceScope.config.nsec?.isNotEmpty == true)
                            Positioned(
                              right: insets.right + Grid.sm,
                              bottom: mobileTabBarTop(context) + Grid.sm,
                              child: Offstage(
                                offstage:
                                    (!homeSelected &&
                                        (strip == null || wide)) ||
                                    !showWorkspaceNavigation,
                                child: PauseWhenCovered(
                                  enabled: true,
                                  child: BestieTranscriptionControl(
                                    key: ValueKey(voiceScope.cacheKey),
                                    scope: voiceScope.cacheKey,
                                    recipient: null,
                                    recoveryOnly: true,
                                    child: const SizedBox.shrink(),
                                  ),
                                ),
                              ),
                            ),
                          if (wide && !hasRail) ...[
                            Positioned(
                              left: insets.left,
                              right: insets.right,
                              bottom: mobileTabBarBottom(paneContext),
                              height: mobileTabBarHeight,
                              child: _NativeControlsGate(
                                // Only iOS hides its native controls under a
                                // covering route; Android's New menu opens
                                // from this button.
                                builder: (_, nativeControlsVisible) =>
                                    defaultTargetPlatform !=
                                            TargetPlatform.iOS ||
                                        nativeControlsVisible
                                    ? Center(
                                        child: navigationBar(Axis.horizontal),
                                      )
                                    : const SizedBox.shrink(),
                              ),
                            ),
                          ],
                        ],
                      );
                    },
                  ),
                ),
              ),
            ),
          ],
        ),
      ),
    );
    bool Function()? step({required bool forward, bool unreadOnly = false}) =>
        switch (conversationStepper.step) {
          null => null,
          final step => () {
            if (!step(forward: forward, unreadOnly: unreadOnly)) return false;
            selectedTab.value = MobileTab.messages;
            return true;
          },
        };
    VoidCallback? stepCommunity(int by) {
      if (OrganizationEnvironment.enabled) return null;
      final communities = ref.read(communityListProvider).value ?? const [];
      final active = communities.indexWhere((c) => c.id == communityId);
      if (communities.length < 2 || active < 0) return null;
      final target = communities[(active + by) % communities.length];
      return () => unawaited(
        ref.read(communityListProvider.notifier).switchCommunity(target.id),
      );
    }

    final shortcuts = AppKeyboardShortcuts(
      // A phone keeps its keyboard's own keys, such as Option+Arrow for the
      // caret; the workspace shortcuts are for the side-by-side layout.
      enabled: wide,
      coverWithin: conversationPaneDetailCover,
      actionFor: (shortcut) => switch (shortcut) {
        AppShortcut.search => handles(openSearch),
        AppShortcut.newChat => handles(newChat.value),
        AppShortcut.activity => handles(openInbox),
        AppShortcut.settings => handles(openSettings),
        AppShortcut.focusComposer => handles(shortcutComposerFocus()),
        AppShortcut.previousConversation => step(forward: false),
        AppShortcut.nextConversation => step(forward: true),
        AppShortcut.previousUnreadConversation => step(
          forward: false,
          unreadOnly: true,
        ),
        AppShortcut.nextUnreadConversation => step(
          forward: true,
          unreadOnly: true,
        ),
        AppShortcut.previousCommunity => handles(stepCommunity(-1)),
        AppShortcut.nextCommunity => handles(stepCommunity(1)),
        AppShortcut.help || AppShortcut.back => null,
      },
      onCommunity: (index) {
        if (OrganizationEnvironment.enabled) return false;
        final communities = ref.read(communityListProvider).value ?? const [];
        if (index >= communities.length) return false;
        unawaited(
          ref
              .read(communityListProvider.notifier)
              .switchCommunity(communities[index].id),
        );
        return true;
      },
      // Mod+[ leaves a screen opened over Home, unless it refuses to close.
      onBackWhenCovered: () {
        unawaited(Navigator.of(context).maybePop());
        return true;
      },
      child: workspace,
    );
    return defaultTargetPlatform == TargetPlatform.android
        ? MenuSnapshotBoundary(child: shortcuts)
        : shortcuts;
  }
}

/// Builds [builder] with whether Home's native controls may show: Home is the
/// current route and nothing is covering it.
///
/// Only this leaf depends on Home's route, so a route or sheet opening above
/// Home rebuilds these controls and not the channel inventory.
class _NativeControlsGate extends HookWidget {
  const _NativeControlsGate({required this.builder});

  final Widget Function(BuildContext context, bool nativeControlsVisible)
  builder;

  @override
  Widget build(BuildContext context) {
    return builder(context, useNativeRouteControlsVisible(context));
  }
}
