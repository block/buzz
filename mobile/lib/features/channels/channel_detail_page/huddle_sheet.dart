part of '../channel_detail_page.dart';

const _huddleLifetime = Duration(hours: 1);
const _huddleAvatarRadius = 52.0;
const _huddleAvatarFrameSize = 128.0;
const _huddleSpeakingRingSize = 120.0;
const _huddleParticipantLabelSpace = 28.0;
const _huddleDenseParticipantThreshold = 6;

final _huddleParticipantProfileUpdatesProvider = NotifierProvider.autoDispose
    .family<_HuddleParticipantProfileUpdates, int, String>(
      _HuddleParticipantProfileUpdates.new,
    );

final _huddleLogicalParticipantPubkeysProvider = Provider.autoDispose
    .family<List<String>, String>((ref, channelId) {
      // Select only roster-relevant fields. Watching the whole session would
      // recompute at the 50 ms speaker-level flush cadence, restarting the
      // downstream profile subscription ~20x/sec while anyone is speaking.
      final session = ref.watch(
        huddleSessionProvider.select(
          (state) => (
            ephemeralChannelId: state.ephemeralChannelId,
            currentPubkey: state.currentPubkey,
            participantPubkeys: state.participantPubkeys,
            wasAdmitted: state.wasAdmitted,
            parentChannelId: state.parentChannelId,
          ),
        ),
      );
      final backingMembers =
          ref.watch(channelMembersProvider(channelId)).value ??
          const <ChannelMember>[];
      final parent = session.parentChannelId == null
          ? null
          : ref.watch(channelByIdProvider(session.parentChannelId!));
      final isDm =
          parent?.isDm == true &&
          parent!.participantPubkeys.toSet().length == 2;
      final agentPubkeys = ref.watch(huddleAgentPubkeysProvider(channelId));
      return _huddleParticipantPubkeys(
        sessionParticipantPubkeys: session.ephemeralChannelId == channelId
            ? session.participantPubkeys
            : const [],
        currentPubkey: session.currentPubkey,
        members: session.wasAdmitted
            ? (isDm
                  ? const <ChannelMember>[]
                  : backingMembers.where(
                      (member) => agentPubkeys.contains(
                        member.pubkey.trim().toLowerCase(),
                      ),
                    ))
            : backingMembers,
      );
    });

/// Contextual identity labels for one Huddle: its logical participants are
/// the comparison context, and its bot members are agents.
final _huddleIdentityNamesProvider = Provider.autoDispose
    .family<IdentityNames, String>((ref, channelId) {
      final sources = ref.watch(identityNameSourcesProvider);
      final members =
          ref.watch(channelMembersProvider(channelId)).value ??
          const <ChannelMember>[];
      final names = sources.scope(
        ref.watch(_huddleLogicalParticipantPubkeysProvider(channelId)),
        agentPubkeys: ref.watch(huddleAgentPubkeysProvider(channelId)),
        fallbackNames: {
          for (final member in members) member.pubkey: ?member.displayName,
        },
      );
      loadIdentityNameOwners(ref, names);
      return names;
    });

class _HuddleParticipantProfileUpdates extends Notifier<int> {
  _HuddleParticipantProfileUpdates(this.channelId);

  final String channelId;
  void Function()? _unsubscribe;
  int _subscriptionVersion = 0;

  @override
  int build() {
    final relayState = ref.watch(relaySessionProvider);
    final participantPubkeys = ref.watch(
      _huddleLogicalParticipantPubkeysProvider(channelId),
    );
    final subscriptionVersion = ++_subscriptionVersion;
    _clearSubscription();
    ref.onDispose(() {
      _subscriptionVersion++;
      _clearSubscription();
    });

    if (participantPubkeys.isEmpty) return 0;
    ref.read(userCacheProvider.notifier).preload(participantPubkeys);
    if (relayState.status == SessionStatus.connected) {
      Future.microtask(
        () => _subscribe(participantPubkeys, subscriptionVersion),
      );
    }
    return 0;
  }

  Future<void> _subscribe(
    List<String> participantPubkeys,
    int subscriptionVersion,
  ) async {
    try {
      final unsubscribe = await ref
          .read(relaySessionProvider.notifier)
          .subscribe(
            NostrFilter(
              kinds: const [0],
              authors: participantPubkeys,
              limit: 0,
            ).copyWithSince(DateTime.now().millisecondsSinceEpoch ~/ 1000 - 5),
            (event) {
              if (!_isCurrent(subscriptionVersion)) return;
              ref.read(userCacheProvider.notifier).cacheProfileEvent(event);
              state++;
            },
          );
      if (!_isCurrent(subscriptionVersion)) {
        unsubscribe();
        return;
      }
      _unsubscribe = unsubscribe;
    } catch (error) {
      if (_isCurrent(subscriptionVersion)) {
        debugPrint('[HuddleProfiles] live profile subscription failed: $error');
      }
    }
  }

  bool _isCurrent(int subscriptionVersion) =>
      subscriptionVersion == _subscriptionVersion;

  void _clearSubscription() {
    _unsubscribe?.call();
    _unsubscribe = null;
  }
}

List<String> _huddleParticipantPubkeys({
  required Iterable<String> sessionParticipantPubkeys,
  required String? currentPubkey,
  required Iterable<ChannelMember> members,
}) {
  final localPubkey = currentPubkey?.toLowerCase();
  final pubkeys = <String>{};
  for (final pubkey in sessionParticipantPubkeys) {
    final normalized = pubkey.trim().toLowerCase();
    if (normalized.isNotEmpty && normalized != localPubkey) {
      pubkeys.add(normalized);
    }
  }
  for (final member in members) {
    final normalized = member.pubkey.trim().toLowerCase();
    if (normalized.isNotEmpty && normalized != localPubkey) {
      pubkeys.add(normalized);
    }
  }
  if (localPubkey != null && localPubkey.isNotEmpty) {
    pubkeys.add(localPubkey);
  }
  return List.unmodifiable(pubkeys);
}

class _HuddleInvite {
  final String parentChannelId;
  final String ephemeralChannelId;
  final String startedBy;
  final String startedEventId;

  const _HuddleInvite({
    required this.parentChannelId,
    required this.ephemeralChannelId,
    required this.startedBy,
    required this.startedEventId,
  });
}

class ChannelHuddleRow extends ConsumerWidget {
  const ChannelHuddleRow({super.key, required this.channel});

  final Channel channel;

  @override
  Widget build(BuildContext context, WidgetRef ref) =>
      channelHuddleActionRow(context, ref, channel);
}

AppListRow channelHuddleActionRow(
  BuildContext context,
  WidgetRef ref,
  Channel channel,
) {
  final provider = huddleLifecycleProvider(channel.id);
  final container = ProviderScope.containerOf(context, listen: false);
  final events = container.exists(provider) ? ref.watch(provider).value : null;
  final action = _huddleNavigationAction(
    context,
    ref,
    channel,
    events ?? const [],
  );
  return AppListRow(
    icon: BuzzIcons.headphones,
    title: action.label == 'Start Huddle' ? 'Start a huddle' : action.label,
    onTap: action.onPressed == null
        ? null
        : () async {
            final session = ref.read(huddleSessionProvider);
            final config = ref.read(relayConfigProvider);
            try {
              final history =
                  container.exists(provider) ||
                      (session.isInSession &&
                          session.parentChannelId == channel.id)
                  ? const <NostrEvent>[]
                  : await ref
                        .read(relaySessionProvider.notifier)
                        .fetchHistory(NostrFilters.huddleLifecycle(channel.id));
              if (!context.mounted || ref.read(relayConfigProvider) != config) {
                return;
              }
              final current = [
                ...history,
                if (container.exists(provider)) ...?ref.read(provider).value,
              ];
              final latest = _huddleNavigationAction(
                context,
                ref,
                channel,
                current,
                sessionSnapshot: ref.read(huddleSessionProvider),
              );
              if (latest.onPressed != null) {
                await Future<void>.sync(latest.onPressed!);
              }
            } catch (error) {
              if (context.mounted) {
                ScaffoldMessenger.of(context).showFeedbackSnackBar(
                  SnackBar(content: Text(_huddleActionError(error))),
                  kind: ToastKind.error,
                );
              }
            }
          },
  );
}

class _HuddleButton extends ConsumerWidget {
  const _HuddleButton({
    required this.channel,
    required this.events,
    this.voiceAgent,
  });

  final Channel channel;
  final List<NostrEvent> events;
  final String? voiceAgent;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final action = _huddleNavigationAction(
      context,
      ref,
      channel,
      events,
      voiceAgent: voiceAgent,
    );
    return IconButton(
      key: const ValueKey('channel-huddle-button'),
      color: context.colors.primary,
      onPressed: action.onPressed,
      tooltip: action.label,
      icon: const Icon(BuzzIcons.headphones, size: 22),
    );
  }
}

IosNavigationAction _huddleNavigationAction(
  BuildContext context,
  WidgetRef ref,
  Channel channel,
  List<NostrEvent> events, {
  String? voiceAgent,
  HuddleSessionState? sessionSnapshot,
}) {
  final session =
      sessionSnapshot ?? ref.watch<HuddleSessionState>(huddleSessionProvider);
  final latestStart = _activeHuddleStart(events);
  final unavailableFailure =
      session.phase == HuddleSessionPhase.failed &&
      _isUnavailableHuddleError(session.error);
  final activeStart =
      unavailableFailure &&
          session.startedEventId == latestStart?.startedEventId
      ? null
      : latestStart;
  final isCurrentParent =
      session.parentChannelId == channel.id &&
      session.ephemeralChannelId != null &&
      session.phase != HuddleSessionPhase.idle &&
      !unavailableFailure;
  final disabledByOtherHuddle =
      session.isInSession && session.parentChannelId != channel.id;

  return IosNavigationAction(
    symbol: 'headphones',
    onPressed: disabledByOtherHuddle
        ? null
        : () async {
            if (isCurrentParent) {
              _showMobileHuddleCall(
                context: context,
                ref: ref,
                invite: _HuddleInvite(
                  parentChannelId: channel.id,
                  ephemeralChannelId: session.ephemeralChannelId!,
                  startedBy: session.isCreator
                      ? session.currentPubkey ?? ''
                      : '',
                  startedEventId: session.startedEventId ?? '',
                ),
              );
              return;
            }
            if (activeStart != null) {
              await _openMobileHuddle(
                context: context,
                ref: ref,
                invite: activeStart,
              );
              return;
            }
            // The header button is easy to hit by accident, so a new call asks first.
            final confirmed = await showConfirmation(
              context: context,
              title: 'Start a Huddle?',
              message: voiceAgent == null
                  ? 'Your microphone will turn on, and others in this conversation can join.'
                  : 'Your microphone will turn on and your Codex agent will be invited. Keep Buzz open on the desktop running this agent.',
              confirmLabel: 'Start Huddle',
            );
            if (!confirmed || !context.mounted) return;
            try {
              if (!context.mounted) return;
              await ref
                  .read(mobileHuddleControllerProvider.notifier)
                  .start(parentChannelId: channel.id, agentPubkey: voiceAgent);
              if (!context.mounted) return;
              final started = ref.read(huddleSessionProvider);
              final ephemeralChannelId = started.ephemeralChannelId;
              if (ephemeralChannelId == null) return;
              _showMobileHuddleCall(
                context: context,
                ref: ref,
                invite: _HuddleInvite(
                  parentChannelId: channel.id,
                  ephemeralChannelId: ephemeralChannelId,
                  startedBy: started.currentPubkey ?? '',
                  startedEventId: started.startedEventId ?? '',
                ),
              );
            } catch (error) {
              if (!context.mounted) return;
              ScaffoldMessenger.of(context).showFeedbackSnackBar(
                SnackBar(content: Text(_huddleActionError(error))),
                kind: ToastKind.error,
              );
            }
          },
    label: disabledByOtherHuddle
        ? 'Leave your current Huddle first'
        : activeStart != null || isCurrentParent
        ? 'Open Huddle'
        : 'Start Huddle',
  );
}

class _HuddleJoinSurface extends HookConsumerWidget {
  const _HuddleJoinSurface({
    required this.message,
    required this.allMessages,
    required this.parentChannelId,
    required this.isMember,
    required this.isArchived,
    required this.isOwn,
  });

  final TimelineMessage message;
  final List<TimelineMessage> allMessages;
  final String parentChannelId;
  final bool isMember;
  final bool isArchived;
  final bool isOwn;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final ephemeralChannelId = message.systemEvent?.ephemeralChannelId;
    if (ephemeralChannelId == null) return const SizedBox.shrink();
    final session = ref.watch(huddleSessionProvider);
    final isThisSession =
        session.ephemeralChannelId == ephemeralChannelId &&
        session.phase != HuddleSessionPhase.idle;
    final unavailable =
        isThisSession &&
        session.phase == HuddleSessionPhase.failed &&
        _isUnavailableHuddleError(session.error);
    final ended = _huddleEnded(
      start: message,
      allMessages: allMessages,
      ephemeralChannelId: ephemeralChannelId,
    );
    final now = useState(DateTime.now());
    final stale =
        now.value.difference(
          DateTime.fromMillisecondsSinceEpoch(message.createdAt * 1000),
        ) >
        _huddleLifetime;
    final blockedByOtherHuddle = session.isInSession && !isThisSession;
    final canJoin =
        isMember && !isArchived && !ended && !stale && !blockedByOtherHuddle;

    useEffect(() {
      if (ended || stale || unavailable) return null;
      final timer = Timer.periodic(const Duration(seconds: 1), (_) {
        now.value = DateTime.now();
      });
      return timer.cancel;
    }, [ended, stale, unavailable]);
    final historyState = (ended || stale) && !isThisSession;
    // Like desktop, keep the conversation reachable before the membership
    // cache loads. The history read still enforces the relay's access rules.
    final historyMembership = ref.watch(
      huddleHistoryMembershipProvider(ephemeralChannelId),
    );
    final viewHistory = historyState && historyMembership != false;
    final label = viewHistory
        ? 'View'
        : unavailable
        ? 'Start new'
        : switch ((isThisSession, session.phase, ended || stale)) {
            (true, HuddleSessionPhase.connected, _) => 'Open',
            (true, HuddleSessionPhase.interrupted, _) => 'Open',
            (true, HuddleSessionPhase.reconnecting, _) => 'Reconnecting',
            (true, HuddleSessionPhase.failed, _) => 'Retry',
            (true, _, _) => 'Joining',
            (_, _, true) => 'Ended',
            _ => 'Join',
          };

    return Padding(
      padding: const EdgeInsets.only(top: Grid.xxs),
      child: Align(
        alignment: isOwn ? Alignment.centerRight : Alignment.centerLeft,
        child: Container(
          key: ValueKey('huddle-card-${message.id}'),
          padding: const EdgeInsets.symmetric(
            vertical: Grid.xxs,
            horizontal: Grid.twelve,
          ),
          decoration: BoxDecoration(
            color: context.huddleCardSurface,
            borderRadius: BorderRadius.circular(Radii.control),
            border: Border.all(color: context.huddleCardBorder),
          ),
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              ExcludeSemantics(
                child: Container(
                  width: 32,
                  height: 32,
                  decoration: historyState || unavailable
                      ? BoxDecoration(
                          shape: BoxShape.circle,
                          color: context.huddleCardEndedSurface,
                        )
                      : null,
                  child: Icon(
                    historyState || unavailable
                        ? BuzzIcons.phoneEnd
                        : BuzzIcons.headphones,
                    size: 22,
                    color: historyState || unavailable
                        ? context.huddleCardEndedText
                        : context.huddleCardText,
                  ),
                ),
              ),
              const SizedBox(width: Grid.xxs),
              Flexible(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      historyState || unavailable
                          ? 'Huddle ended'
                          : 'Huddle in progress',
                      style: context.textTheme.labelLarge?.copyWith(
                        color: context.huddleCardText,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    _HuddleCardSummary(
                      message: message,
                      allMessages: allMessages,
                      parentChannelId: parentChannelId,
                      now: now.value,
                      finished: historyState || unavailable,
                    ),
                  ],
                ),
              ),
              const SizedBox(width: Grid.xxs),
              FilledButton.tonal(
                key: ValueKey('huddle-$label-$ephemeralChannelId'),
                style: FilledButton.styleFrom(
                  backgroundColor: context.huddleCardControl,
                  foregroundColor: context.huddleCardText,
                  minimumSize: const Size(48, 32),
                  tapTargetSize: MaterialTapTargetSize.padded,
                  padding: const EdgeInsets.symmetric(horizontal: Grid.xs),
                  shape: const StadiumBorder(),
                ),
                onPressed: viewHistory
                    ? () => Navigator.of(context).push(
                        MaterialPageRoute<void>(
                          builder: (_) =>
                              _HuddleHistoryPage(channelId: ephemeralChannelId),
                        ),
                      )
                    : (canJoin || isThisSession) &&
                          session.phase != HuddleSessionPhase.leaving
                    ? () => unavailable
                          ? unawaited(
                              _startMobileHuddleFromChannel(
                                context: context,
                                ref: ref,
                                parentChannelId: parentChannelId,
                              ),
                            )
                          : _openMobileHuddle(
                              context: context,
                              ref: ref,
                              invite: _HuddleInvite(
                                parentChannelId: parentChannelId,
                                ephemeralChannelId: ephemeralChannelId,
                                startedBy: message.pubkey,
                                startedEventId: message.id,
                              ),
                            )
                    : null,
                child: Text(label),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

bool _huddleEnded({
  required TimelineMessage start,
  required List<TimelineMessage> allMessages,
  required String ephemeralChannelId,
}) => allMessages.any((candidate) {
  final event = candidate.systemEvent;
  return candidate.createdAt >= start.createdAt &&
      event?.type == SystemEventType.huddleEnded &&
      event?.ephemeralChannelId == ephemeralChannelId;
});

Future<void> _startMobileHuddleFromChannel({
  required BuildContext context,
  required WidgetRef ref,
  required String parentChannelId,
}) async {
  try {
    await ref
        .read(mobileHuddleControllerProvider.notifier)
        .start(parentChannelId: parentChannelId);
    if (!context.mounted) return;
    final session = ref.read(huddleSessionProvider);
    final ephemeralChannelId = session.ephemeralChannelId;
    if (ephemeralChannelId == null ||
        session.phase == HuddleSessionPhase.failed) {
      throw StateError(session.error ?? 'Unable to start a new Huddle.');
    }
    _showMobileHuddleCall(
      context: context,
      ref: ref,
      invite: _HuddleInvite(
        parentChannelId: parentChannelId,
        ephemeralChannelId: ephemeralChannelId,
        startedBy: session.currentPubkey ?? '',
        startedEventId: session.startedEventId ?? '',
      ),
    );
  } catch (error) {
    if (!context.mounted) return;
    ScaffoldMessenger.of(context).showFeedbackSnackBar(
      SnackBar(content: Text(_huddleActionError(error))),
      kind: ToastKind.error,
    );
  }
}

void _showMobileHuddleCall({
  required BuildContext context,
  required WidgetRef ref,
  required _HuddleInvite invite,
}) {
  ref.read(mobileHuddlePresentationProvider.notifier).showFullScreen();
  unawaited(
    Navigator.of(
      context,
      rootNavigator: true,
    ).push<void>(_mobileHuddleCallRoute(context: context, invite: invite)),
  );
}

PageRouteBuilder<void> _mobileHuddleCallRoute({
  required BuildContext context,
  required _HuddleInvite invite,
}) {
  final reduceMotion = MediaQuery.disableAnimationsOf(context);
  return PageRouteBuilder<void>(
    opaque: true,
    transitionDuration: reduceMotion
        ? Duration.zero
        : const Duration(milliseconds: 280),
    reverseTransitionDuration: reduceMotion
        ? Duration.zero
        : const Duration(milliseconds: 220),
    pageBuilder: (_, _, _) => _MobileHuddleCallPage(invite: invite),
    transitionsBuilder: (_, animation, _, child) {
      if (reduceMotion) return child;
      return SlideTransition(
        position: Tween<Offset>(begin: const Offset(0, 1), end: Offset.zero)
            .animate(
              CurvedAnimation(
                parent: animation,
                curve: Curves.easeOutCubic,
                reverseCurve: Curves.easeInCubic,
              ),
            ),
        child: child,
      );
    },
  );
}

Future<void> _startReplacementHuddle({
  required BuildContext context,
  required WidgetRef ref,
  required String parentChannelId,
}) async {
  try {
    await ref
        .read(mobileHuddleControllerProvider.notifier)
        .start(parentChannelId: parentChannelId);
    if (!context.mounted) return;
    final session = ref.read(huddleSessionProvider);
    final ephemeralChannelId = session.ephemeralChannelId;
    if (ephemeralChannelId == null ||
        session.phase == HuddleSessionPhase.failed) {
      throw StateError(session.error ?? 'Unable to start a new Huddle.');
    }
    ref.read(mobileHuddlePresentationProvider.notifier).showFullScreen();
    Navigator.of(context, rootNavigator: true).pushReplacement<void, void>(
      _mobileHuddleCallRoute(
        context: context,
        invite: _HuddleInvite(
          parentChannelId: parentChannelId,
          ephemeralChannelId: ephemeralChannelId,
          startedBy: session.currentPubkey ?? '',
          startedEventId: session.startedEventId ?? '',
        ),
      ),
    );
  } catch (error) {
    if (!context.mounted) return;
    ScaffoldMessenger.of(context).showFeedbackSnackBar(
      SnackBar(content: Text(_huddleActionError(error))),
      kind: ToastKind.error,
    );
  }
}

class _MobileHuddleCallPage extends ConsumerWidget {
  const _MobileHuddleCallPage({required this.invite});

  final _HuddleInvite invite;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final session = ref.watch(huddleSessionProvider);
    final sessionController = ref.read(huddleSessionProvider.notifier);
    final lifecycleController = ref.read(
      mobileHuddleControllerProvider.notifier,
    );
    final presentationController = ref.read(
      mobileHuddlePresentationProvider.notifier,
    );

    final connected =
        session.phase == HuddleSessionPhase.connected ||
        session.phase == HuddleSessionPhase.interrupted;
    final unavailable =
        session.phase == HuddleSessionPhase.failed &&
        _isUnavailableHuddleError(session.error);
    final needsMicrophoneSettings =
        session.phase == HuddleSessionPhase.failed &&
        !unavailable &&
        session.microphonePermissionRequired;
    final localPubkey = session.currentPubkey?.toLowerCase();
    // In DMs, only admitted audio peers appear as connected participants.
    final participantPubkeys = ref.watch(
      _huddleLogicalParticipantPubkeysProvider(invite.ephemeralChannelId),
    );
    final remotePubkeys = participantPubkeys
        .where((pubkey) => pubkey != localPubkey)
        .toList(growable: false);
    ref.read(userCacheProvider.notifier).preload(participantPubkeys);
    ref.watch(
      _huddleParticipantProfileUpdatesProvider(invite.ephemeralChannelId),
    );
    final profiles = ref.watch(userCacheProvider);
    final directoryDisplayNames = ref.watch(agentDirectoryDisplayNamesProvider);
    final huddleNames = ref.watch(
      _huddleIdentityNamesProvider(invite.ephemeralChannelId),
    );
    final huddleLabels = {
      for (final pubkey in remotePubkeys) pubkey: huddleNames.labelFor(pubkey),
    };
    final huddleTypingEntries = ref.watch(
      channelTypingProvider(invite.ephemeralChannelId),
    );
    final parentAgentPubkeys = ref.watch(
      agentMentionPubkeysProvider(invite.parentChannelId),
    );
    // Ephemeral Huddle agent membership is authoritative for native
    // enrollment; parent classification is only best-effort and may miss a
    // valid Huddle agent. Union both so a Huddle-only agent still enters the
    // preparing state.
    final huddleBotPubkeys = ref.watch(
      huddleAgentPubkeysProvider(invite.ephemeralChannelId),
    );
    final workingAgentPubkeys = <String>{
      for (final entry in huddleTypingEntries)
        if (parentAgentPubkeys.contains(entry.pubkey.toLowerCase()) ||
            huddleBotPubkeys.contains(entry.pubkey.toLowerCase()))
          entry.pubkey.toLowerCase(),
    };
    final reactionSenderName = _huddleReactionSenderName(
      localPubkey: localPubkey,
      profile: localPubkey == null ? null : profiles[localPubkey],
    );

    final (retryTooltip, retryIcon, onRetry) = switch (true) {
      _ when unavailable => (
        'Start a new Huddle',
        BuzzIcons.headphones,
        () => unawaited(
          _startReplacementHuddle(
            context: context,
            ref: ref,
            parentChannelId: invite.parentChannelId,
          ),
        ),
      ),
      _ when needsMicrophoneSettings => (
        'Open Settings',
        BuzzIcons.settings,
        () => unawaited(sessionController.openMicrophoneSettings()),
      ),
      _ => (
        'Try again',
        BuzzIcons.refreshCw,
        () => unawaited(
          lifecycleController.join(
            parentChannelId: invite.parentChannelId,
            ephemeralChannelId: invite.ephemeralChannelId,
            startedBy: invite.startedBy,
            startedEventId: invite.startedEventId,
          ),
        ),
      ),
    };

    final strip = defaultTargetPlatform == TargetPlatform.iOS
        ? DuoToolbarScope.maybeStripOf(context) ??
              FoldGeometry.of(context).strip
        : null;
    return PopScope<void>(
      onPopInvokedWithResult: (didPop, _) {
        if (didPop &&
            ref.read(mobileHuddlePresentationProvider) ==
                MobileHuddlePresentation.fullScreen) {
          presentationController.minimize();
        }
      },
      child: Scaffold(
        backgroundColor: context.colors.surface,
        body: _HuddleCallLayout(
          strip: strip,
          header: _HuddleCallHeader(
            inRail: strip != null,
            isLeaving: session.phase == HuddleSessionPhase.leaving,
            onMinimize: () {
              presentationController.minimize();
              Navigator.of(context).pop();
            },
            onLeave: () {
              presentationController.hide();
              final leaving = lifecycleController.leave();
              Navigator.of(context).pop();
              unawaited(
                leaving.catchError((Object error) {
                  debugPrint('[MobileHuddle] leave failed: $error');
                }),
              );
            },
          ),
          content: Column(
            children: [
              _HuddleAgentConnectionNotice(invite: invite),
              if (session.issue case final String issue
                  when session.isConnected)
                Semantics(liveRegion: true, child: Text(issue)),
              Expanded(
                child: _HuddleCallParticipants(
                  connected: connected,
                  error: session.phase == HuddleSessionPhase.failed
                      ? unavailable
                            ? 'This Huddle is no longer available.'
                            : session.error ?? 'Huddle audio failed.'
                      : null,
                  profiles: profiles,
                  fallbackLabels: directoryDisplayNames,
                  contextualLabels: huddleLabels,
                  remotePubkeys: remotePubkeys,
                  localPubkey: localPubkey,
                  activeSpeakerPubkeys: session.activeSpeakerPubkeys,
                  speakerLevels: session.speakerLevels,
                  workingAgentPubkeys: workingAgentPubkeys,
                  agentPubkeys: huddleBotPubkeys,
                  retryTooltip: retryTooltip,
                  retryIcon: retryIcon,
                  onRetry: onRetry,
                  onParticipantTap: (pubkey) {
                    final isSelf = pubkey == localPubkey || pubkey.isEmpty;
                    _showHuddleParticipantSpotlight(
                      context: context,
                      ephemeralChannelId: invite.ephemeralChannelId,
                      pubkey: pubkey,
                      isSelf: isSelf,
                    );
                  },
                  onOverflowTap: () => _showHuddleParticipantRoster(
                    context: context,
                    ephemeralChannelId: invite.ephemeralChannelId,
                  ),
                ),
              ),
            ],
          ),
          // Side rooms stay live while main reconnects, so mute stays reachable.
          controls:
              connected || session.phase == HuddleSessionPhase.reconnecting
              ? _HuddleCallControls(
                  inRail: strip != null,
                  isMuted: session.isMuted,
                  isSpeakerEnabled: session.isSpeakerEnabled,
                  onToggleMute: () =>
                      unawaited(sessionController.setMuted(!session.isMuted)),
                  onToggleSpeaker: () => unawaited(
                    sessionController.setSpeakerEnabled(
                      !session.isSpeakerEnabled,
                    ),
                  ),
                  onReact: () => showEmojiPicker(
                    context: context,
                    onSelect: (emoji) {
                      ref.read(recentEmojiProvider.notifier).record(emoji);
                      _burstHuddleReaction(
                        ref: ref,
                        fallbackContext: context,
                        emoji: emoji,
                        senderPubkey: localPubkey,
                      );
                      unawaited(
                        ref
                            .read(channelActionsProvider)
                            .sendHuddleReaction(
                              channelId: invite.ephemeralChannelId,
                              emoji: emoji,
                              senderName: reactionSenderName,
                            )
                            .catchError((Object error) {
                              if (!context.mounted) return;
                              ScaffoldMessenger.of(
                                context,
                              ).showFeedbackSnackBar(
                                const SnackBar(
                                  content: Text('Reaction failed'),
                                ),
                                kind: ToastKind.error,
                              );
                            }),
                      );
                    },
                  ),
                )
              : const SizedBox(height: Grid.xxl),
        ),
      ),
    );
  }
}

String _huddleReactionSenderName({
  required String? localPubkey,
  required UserProfile? profile,
}) {
  final displayName = profile?.displayName?.trim();
  if (displayName?.isNotEmpty == true) return displayName!;
  if (localPubkey?.isNotEmpty == true) {
    return 'Participant ${shortPubkey(localPubkey!)}';
  }
  return 'Someone';
}

class _HuddleCallHeader extends StatelessWidget {
  const _HuddleCallHeader({
    required this.isLeaving,
    this.inRail = false,
    required this.onMinimize,
    required this.onLeave,
  });

  final bool inRail;
  final bool isLeaving;
  final VoidCallback onMinimize;
  final VoidCallback onLeave;

  @override
  Widget build(BuildContext context) {
    final minimize = defaultTargetPlatform == TargetPlatform.iOS
        ? _HuddleRoundControl(
            useGlass: true,
            key: const ValueKey('huddle-minimize'),
            tooltip: 'Minimize',
            icon: BuzzIcons.chevronDown,
            dimension: _huddleRailControlSize,
            foregroundColor: context.colors.onSurface,
            backgroundColor: context.colors.surfaceContainerHighest,
            useHapticFeedback: true,
            onPressed: onMinimize,
          )
        : IconButton(
            key: const ValueKey('huddle-minimize'),
            tooltip: 'Minimize',
            onPressed: () {
              unawaited(HapticFeedback.selectionClick());
              onMinimize();
            },
            icon: const Icon(BuzzIcons.chevronDown, size: 32),
          );
    final leave = _HuddleRoundControl(
      dimension: inRail ? _huddleRailControlSize : 64,
      useGlass: true,
      key: const ValueKey('huddle-leave'),
      tooltip: 'Leave Huddle',
      icon: BuzzIcons.phoneOff,
      foregroundColor: context.colors.error,
      backgroundColor: context.colors.surfaceContainerHighest,
      useHapticFeedback: true,
      onPressed: isLeaving ? null : onLeave,
    );
    if (inRail) {
      return Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          leave,
          const SizedBox(height: _huddleRailControlGap),
          minimize,
        ],
      );
    }
    return SizedBox(
      height: 72,
      child: Row(children: [minimize, const Spacer(), leave]),
    );
  }
}

_HuddleInvite? _activeHuddleStart(List<NostrEvent> events) {
  final endedAt = <String, int>{};
  for (final event in events) {
    if (event.kind != EventKind.huddleEnded) continue;
    final parsed = SystemEvent.fromHuddleEvent(event);
    final id = parsed?.ephemeralChannelId;
    if (id != null && event.createdAt > (endedAt[id] ?? 0)) {
      endedAt[id] = event.createdAt;
    }
  }
  final starts =
      events.where((event) => event.kind == EventKind.huddleStarted).toList()
        ..sort((left, right) => right.createdAt.compareTo(left.createdAt));
  final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
  for (final event in starts) {
    if (now - event.createdAt > _huddleLifetime.inSeconds) continue;
    final parsed = SystemEvent.fromHuddleEvent(event);
    final ephemeralChannelId = parsed?.ephemeralChannelId;
    final parentChannelId = event.channelId;
    if (ephemeralChannelId == null || parentChannelId == null) continue;
    if ((endedAt[ephemeralChannelId] ?? 0) >= event.createdAt) continue;
    return _HuddleInvite(
      parentChannelId: parentChannelId,
      ephemeralChannelId: ephemeralChannelId,
      startedBy: event.pubkey,
      startedEventId: event.id,
    );
  }
  return null;
}

String _huddleActionError(Object error) {
  final message = error.toString();
  return message
      .replaceFirst('Bad state: ', '')
      .replaceFirst('Invalid argument(s): ', '');
}

bool _isUnavailableHuddleError(String? error) =>
    error?.trim().toLowerCase() == 'not a member';
