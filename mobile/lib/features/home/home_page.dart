import 'dart:async';
import '../../shared/widgets/native_route_controls.dart';
import 'dart:ui' as ui;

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
import '../../shared/plugins/web_plugin_page.dart';
import '../activity/activity_page.dart';
import '../activity/inbox_unread_provider.dart';
import '../channels/channels_page.dart';
import '../search/search_page.dart';
import 'home_screen_shortcut_host.dart';
import 'messages_navigation_bar.dart';
import '../../shared/widgets/covered_route_keyboard_insets.dart';

class HomePage extends HookConsumerWidget {
  const HomePage({
    required this.settingsPageBuilder,
    required this.onAgents,
    required this.defaultAgentBuilder,
    required this.openBestieConversation,
    this.communityInvitePageBuilder,
    this.mePageBuilder,
    this.backgroundHost,
    this.communityAppearancePageBuilder,
    super.key,
  });

  final WidgetBuilder settingsPageBuilder;
  final ValueChanged<BuildContext> onAgents;
  final WidgetBuilder defaultAgentBuilder;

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
        ? 375.0
        : null;
    final showWorkspaceNavigation = wide || conversations.selectedId == null;
    // A phone's tab bar spans the window. Side by side, it belongs to the
    // sidebar, so it never covers the conversation's composer.
    final phoneNavigation = strip == null && !wide && showWorkspaceNavigation;

    final communitySurfaceProgress = useState(0.0);
    final recordingFocus = useState(false);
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
    final solo = mePageBuilder?.call(context, newChat, newWorkspace);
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
    final messages = ChannelsPage(
      settingsPageBuilder: settingsPageBuilder,
      onSearch: openSearch,
      messagesActionsBuilder: (openSwitcher, avatarKey) {
        final moreActions = [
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
          (
            label: 'Agents',
            symbol: 'agent',
            onPressed: () => onAgents(context),
          ),
          (
            label: 'Docs',
            symbol: 'doc',
            onPressed: () => openPage(
              (_) => const WebPluginPage(
                plugin: 'buzz.docs',
                title: 'Docs',
                asset: 'assets/plugins/docs/index.html',
              ),
            ),
          ),
          if (communityAppearancePageBuilder != null)
            (
              label: 'Appearance',
              symbol: 'circle.lefthalf.filled',
              onPressed: () => openPage(communityAppearancePageBuilder!),
            ),
          (label: 'Settings', symbol: 'gearshape', onPressed: openSettings),
        ];
        return [
          _NativeControlsGate(
            builder: (_, nativeControlsVisible) =>
                defaultTargetPlatform == TargetPlatform.iOS &&
                    !nativeControlsVisible
                ? const SizedBox.square(dimension: buzzNavigationActionSize)
                : Stack(
                    alignment: Alignment.center,
                    children: [
                      defaultTargetPlatform == TargetPlatform.iOS &&
                              !recordingFocus.value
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
          ),
          const SizedBox(width: Grid.xs),
          SizedBox(
            key: avatarKey,
            child:
                defaultTargetPlatform == TargetPlatform.iOS &&
                    !recordingFocus.value
                ? IosMessageCreateButton(
                    actions: moreActions,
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
                : recordingFocus.value &&
                      defaultTargetPlatform == TargetPlatform.iOS
                ? SizedBox.square(
                    dimension: buzzNavigationActionSize,
                    child: DecoratedBox(
                      decoration: BoxDecoration(
                        shape: BoxShape.circle,
                        color: context.colors.surfaceContainerHighest,
                      ),
                      child: Center(
                        child: ClipOval(
                          child: CommunityAvatar(
                            name: communityName,
                            relayUrl: community?.relayUrl,
                            size: 36,
                          ),
                        ),
                      ),
                    ),
                  )
                : AndroidExpandingMenuButton(
                    label: 'Community menu',
                    backgroundColor: context.colors.surfaceContainerHighest,
                    actions: moreActions,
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
        ];
      },
      soloSliver: solo,
      newChannelAction: newChannel,
      newDmAction: newDm,
      conversationStepper: conversationStepper,
      communityInvitePageBuilder: communityInvitePageBuilder,
      communityAppearancePageBuilder: communityAppearancePageBuilder,
      onSettingsTransitionProgress: (progress) {
        communitySurfaceProgress.value = progress;
      },
    );
    final focusedMessages = Stack(
      children: [
        ImageFiltered(
          key: const ValueKey('voice-recording-focus'),
          enabled: recordingFocus.value,
          imageFilter: ui.ImageFilter.blur(sigmaX: 6, sigmaY: 6),
          child: ExcludeSemantics(
            excluding: recordingFocus.value,
            child: messages,
          ),
        ),
        Positioned.fill(
          child: IgnorePointer(
            ignoring: !recordingFocus.value,
            child: ColoredBox(
              color: recordingFocus.value
                  ? context.colors.surface.withValues(alpha: 0.18)
                  : Colors.transparent,
            ),
          ),
        ),
      ],
    );
    final bottom = mobileTabBarBottom(context);
    Widget navigationBar(Axis axis) => MessagesNavigationBar(
      axis: axis,
      onRecordingChanged: (value) => recordingFocus.value = value,
      onSearch: openSearch,
      agent: ConversationPaneScope(
        controller: conversations,
        child: Builder(builder: defaultAgentBuilder),
      ),
      creationActions: [
        (label: 'New chat', symbol: 'message.circle', onPressed: newChat.value),
        (label: 'New channel', symbol: 'number', onPressed: newChannel.value),
        (label: 'New DM', symbol: 'person.circle', onPressed: newDm.value),
        (
          label: 'New workspace',
          symbol: 'folder',
          onPressed: newWorkspace.value,
        ),
      ],
    );
    final workspace = DuoWorkspaceScaffold(
      navigationOverflow: 100,
      navigationBuilder: (context, placement) => _NativeControlsGate(
        builder: (_, nativeControlsVisible) =>
            wide ||
                !showWorkspaceNavigation ||
                !nativeControlsVisible ||
                communitySurfaceProgress.value != 0
            ? const SizedBox.shrink()
            : Transform.translate(
                offset: Offset(
                  IosNavigationMetrics.of(context).railCenter(
                        MediaQuery.sizeOf(context),
                        strip!.rect.center.dx,
                      ) -
                      strip.rect.center.dx -
                      (256 -
                              (isCompactDuoWindow(context)
                                  ? duoCoverRailActionSize
                                  : 56)) /
                          2,
                  0,
                ),
                child: SafeArea(
                  bottom: false,
                  child: Padding(
                    // Match the compact composer's safe-area gutter and its
                    // downward resting offset in _ComposerDockFrame.
                    padding: EdgeInsets.only(
                      bottom:
                          (MediaQuery.viewPaddingOf(context).bottom +
                                  Grid.xxs -
                                  Grid.twelve -
                                  Grid.quarter)
                              .clamp(0.0, double.infinity),
                    ),
                    child: Align(
                      alignment: Alignment.bottomCenter,
                      child: navigationBar(Axis.vertical),
                    ),
                  ),
                ),
              ),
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
                  strip: strip,
                  preferredListWidth: sidebarWidth,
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
                      final footer = wide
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
                            child: focusedMessages,
                          ),
                          if (wide) ...[
                            Positioned(
                              left: 0,
                              right: 0,
                              bottom: 0,
                              child: IgnorePointer(
                                child: MobileTabFooterBackdrop(
                                  height: mobileTabFooterBackdropHeight(
                                    paneContext,
                                  ),
                                  tint: paneContext.controlSurface,
                                ),
                              ),
                            ),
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
            if (phoneNavigation)
              Positioned(
                left: 0,
                right: 0,
                bottom: 0,
                child: IgnorePointer(
                  child: MobileTabFooterBackdrop(
                    height: mobileTabFooterBackdropHeight(context),
                    tint: context.controlSurface,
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
          final step => () => step(forward: forward, unreadOnly: unreadOnly),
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
