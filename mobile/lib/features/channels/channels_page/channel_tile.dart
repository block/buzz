part of '../channels_page.dart';

class _ChannelTile extends ConsumerWidget {
  final Channel channel;
  final bool isUnread;
  final bool boldUnread;

  /// Whether unread thread replies or mentions need attention, including
  /// replies also sent to the channel from the reader's threads. They show as
  /// a dot without bolding the label.
  final bool hasAttention;
  final bool hasActivityTarget;
  final bool isMuted;
  final String? currentPubkey;
  final VoidCallback onTap;

  /// The user-defined section this channel currently belongs to, or null.
  final String? sectionId;

  const _ChannelTile({
    super.key,
    required this.channel,
    required this.isUnread,
    required this.boldUnread,
    required this.currentPubkey,
    this.hasAttention = false,
    this.hasActivityTarget = false,
    required this.onTap,
    this.isMuted = false,
    this.sectionId,
  });

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final messages = MessagesSectionOptions.active(context);
    final showAttention =
        hasAttention &&
        !hasActivityTarget &&
        (!isMuted ||
            !ref.watch(
              channelMutesProvider.select(
                (state) => state.confirmedMutedChannelIds.contains(channel.id),
              ),
            ));
    final contentColor = isMuted
        ? navigationMetadataForeground(context)
        : channelNavigationForeground(context);

    final selected =
        ConversationPaneScope.maybeOf(context)?.selectedId == channel.id;
    // The gutter insets only the selection paint; the whole row width
    // still opens the channel and its actions.
    final nativeHold =
        usesIosConversationMenu && (!channel.isDm || channel.isSolo);
    final row = markMessagesRow(
      context,
      GestureDetector(
        behavior: HitTestBehavior.opaque,
        excludeFromSemantics: true,
        onTap: onTap,
        onLongPress: nativeHold
            ? null
            : () => _showChannelActions(context, ref),
        child: Padding(
          padding: EdgeInsets.only(
            left: MessagesSectionOptions.leadingInset(context) - Grid.xxs,
            right: Grid.gutter - Grid.xxs,
          ),
          child: DecoratedBox(
            decoration: BoxDecoration(
              color: selected ? context.colors.primaryContainer : null,
              borderRadius: BorderRadius.circular(Radii.container),
            ),
            child: Semantics(
              onLongPress: nativeHold
                  ? () => _showChannelActions(context, ref)
                  : null,
              selected: selected,
              value: hasAttention || hasActivityTarget
                  ? 'Needs your attention'
                  : null,
              child: InkWell(
                borderRadius: BorderRadius.circular(Radii.container),
                onTap: onTap,
                onLongPress: nativeHold
                    ? null
                    : () => _showChannelActions(context, ref),
                child: Padding(
                  padding: const EdgeInsets.only(
                    left: Grid.xxs,
                    right: Grid.xxs + Grid.half,
                    top: _kChannelRowVerticalPadding,
                    bottom: _kChannelRowVerticalPadding,
                  ),
                  child: Row(
                    children: [
                      if (channel.isDm) ...[
                        SizedBox(
                          width: _kChannelLeadingWidth,
                          child: Align(
                            alignment: Alignment.centerLeft,
                            child: _DmAvatar(
                              channel: channel,
                              currentPubkey: currentPubkey,
                            ),
                          ),
                        ),
                        const SizedBox(width: _kChannelLabelGap),
                      ] else ...[
                        SizedBox(
                          width: _kChannelLeadingWidth,
                          child: Align(
                            alignment: Alignment.centerLeft,
                            child: ConversationRowIcon(
                              glyph: channel.visibility == 'private'
                                  ? BuzzIcons.lock
                                  : BuzzIcons.hash,
                              iconKey: ValueKey('channel-icon-${channel.id}'),
                              size: _kChannelIconSize,
                              color: messages && boldUnread
                                  ? isMuted
                                        ? contentColor
                                        : channelNavigationForeground(
                                            context,
                                            unread: true,
                                          )
                                  : navigationRowIconForeground(context),
                              emphasized: messages && boldUnread,
                            ),
                          ),
                        ),
                        const SizedBox(width: _kChannelLabelGap),
                      ],
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text(
                              ref.watch(
                                identityNameSourcesProvider.select(
                                  (names) => resolveDmChannelDisplayLabel(
                                    channel,
                                    currentPubkey: currentPubkey,
                                    names: names,
                                  ),
                                ),
                              ),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                              style: navigationChatTitleTextStyle.copyWith(
                                color: isMuted
                                    ? contentColor
                                    : channelNavigationForeground(
                                        context,
                                        unread: boldUnread,
                                      ),
                                fontWeight: boldUnread
                                    ? FontWeight.w600
                                    : FontWeight.w400,
                              ),
                            ),
                          ],
                        ),
                      ),
                      ConstrainedBox(
                        constraints: const BoxConstraints(
                          minWidth: Grid.inventoryAccessoryWidth,
                        ),
                        child: Row(
                          mainAxisSize: MainAxisSize.min,
                          mainAxisAlignment: MainAxisAlignment.end,
                          children: [
                            if (channel.isEphemeral) ...[
                              const SizedBox(width: Grid.xxs),
                              _EphemeralBadge(channel: channel),
                            ],
                            if (isMuted) ...[
                              const SizedBox(width: Grid.xxs),
                              SizedBox(
                                width: _kChannelIconSize,
                                child: Center(
                                  child: Icon(
                                    BuzzIcons.bellOff,
                                    size: 12,
                                    color: navigationMetadataForeground(
                                      context,
                                    ),
                                  ),
                                ),
                              ),
                            ],
                            if (showAttention) ...[
                              const SizedBox(width: Grid.xxs),
                              SizedBox(
                                width: _kChannelIconSize,
                                child: Center(
                                  child: Container(
                                    key: ValueKey(
                                      'channel-attention-dot-${channel.id}',
                                    ),
                                    width: 6,
                                    height: 6,
                                    decoration: BoxDecoration(
                                      shape: BoxShape.circle,
                                      color: context.colors.primary,
                                    ),
                                  ),
                                ),
                              ),
                            ],
                            if (!channel.isMember && !channel.isDm)
                              Padding(
                                padding: const EdgeInsets.only(right: Grid.xxs),
                                child: Container(
                                  padding: const EdgeInsets.symmetric(
                                    horizontal: Grid.half + 2,
                                    vertical: 3,
                                  ),
                                  decoration: BoxDecoration(
                                    color: context.colors.primary.withValues(
                                      alpha: 0.1,
                                    ),
                                    borderRadius: BorderRadius.circular(
                                      Radii.sm,
                                    ),
                                  ),
                                  child: Text(
                                    'Open',
                                    style: context.textTheme.labelSmall
                                        ?.copyWith(
                                          color: context.colors.primary,
                                          fontWeight: FontWeight.w600,
                                        ),
                                  ),
                                ),
                              ),
                          ],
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
    );
    if (channel.isDm && !channel.isSolo) return row;
    return IosConversationMenuRow(
      onMenu: (session) => _showChannelActions(context, ref, session),
      child: row,
    );
  }

  void _showChannelActions(
    BuildContext context,
    WidgetRef ref, [
    ConversationMenuSession? session,
  ]) {
    if (!channel.isDm || channel.isSolo) {
      openConversationListDetails(
        context,
        channel,
        currentPubkey,
        isUnread: isUnread || hasAttention || hasActivityTarget,
        sectionId: sectionId,
        nativeSession: session,
        personal:
            channel.isSolo && channel.isPersonalChat(currentPubkey, const []),
      );
      return;
    }
    showChannelActionsSheet(
      context: context,
      channel: channel,
      showDmReadAction: MessagesSectionOptions.active(context),
      // Mark read also clears the dot: the channel mark reads every reply.
      isUnread: isUnread || hasAttention || hasActivityTarget,
      sectionId: sectionId,
    );
  }
}

class _DmAvatar extends HookConsumerWidget {
  final Channel channel;
  final String? currentPubkey;

  const _DmAvatar({required this.channel, required this.currentPubkey});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final normalizedCurrent = currentPubkey?.toLowerCase();
    final otherPubkeys = [
      for (final pk in channel.participantPubkeys)
        if (pk.toLowerCase() != normalizedCurrent) pk.toLowerCase(),
    ];
    final visiblePubkeys = otherPubkeys.isNotEmpty
        ? otherPubkeys
        : channel.participantPubkeys.map((pk) => pk.toLowerCase()).toList();
    final otherPubkey = visiblePubkeys.length == 1
        ? visiblePubkeys.first
        : null;

    // Presence is followed while this row is built; a list releases it when
    // the row scrolls away.
    useEffect(() {
      if (otherPubkey == null) return null;
      return ref.read(presenceCacheProvider.notifier).track([otherPubkey]);
    }, [otherPubkey]);

    if (visiblePubkeys.length > 1) {
      return Container(
        width: _kDmAvatarSize,
        height: _kDmAvatarSize,
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: context.colors.surfaceContainerHighest,
          shape: BoxShape.circle,
          border: Border.all(color: context.colors.outlineVariant),
        ),
        child: Text(
          '${visiblePubkeys.length}',
          style: context.textTheme.labelSmall?.copyWith(
            fontSize: 9,
            color: context.colors.onSurface,
            fontWeight: FontWeight.w600,
            height: 1,
          ),
        ),
      );
    }

    final profile = ref.watch(
      userCacheProvider.select(
        (profiles) => otherPubkey == null ? null : profiles[otherPubkey],
      ),
    );
    final presence = ref.watch(
      presentedPresenceProvider.select(
        (presenceMap) => otherPubkey == null ? null : presenceMap[otherPubkey],
      ),
    );

    // Trigger fetches if not cached yet.
    if (otherPubkey != null && profile == null) {
      ref.read(userCacheProvider.notifier).preload([otherPubkey]);
    }

    final avatarUrl = profile?.avatarUrl;
    // Keyed to the hex public key when the counterpart is unnamed and the
    // profile isn't cached — the compact-npub participant label would
    // otherwise render `N` for every unnamed DM counterpart. Selection skips
    // the current user like the row label does, so the initial always
    // identifies the same counterpart the label names.
    final initial =
        profile?.initial ??
        dmAvatarInitial(channel, currentPubkey: currentPubkey);
    return SizedBox(
      width: _kDmAvatarSize,
      height: _kDmAvatarSize,
      child: Stack(
        clipBehavior: Clip.none,
        children: [
          AvatarImage(
            imageUrl: avatarUrl,
            radius: _kDmAvatarSize / 2,
            backgroundColor: context.controlSurface,
            fallback: Text(
              initial,
              style: context.textTheme.labelSmall?.copyWith(
                fontSize: 9,
                color: context.colors.onPrimaryContainer,
                fontWeight: FontWeight.w600,
              ),
            ),
            isAgent: profile?.isAgent == true,
          ),
          if (presence != null)
            Positioned(
              right: -1,
              bottom: -1,
              child: Container(
                width: 8,
                height: 8,
                decoration: BoxDecoration(
                  color: _presenceColor(context, presence),
                  shape: BoxShape.circle,
                  border: Border.all(
                    color: context.theme.scaffoldBackgroundColor,
                    width: 1.5,
                  ),
                ),
              ),
            ),
        ],
      ),
    );
  }

  Color _presenceColor(BuildContext context, String? presence) {
    return switch (presence) {
      'online' => context.appColors.success,
      'away' => context.appColors.warning,
      _ => context.colors.outline,
    };
  }
}
