part of '../catch_up_page.dart';

class _FeedCard extends HookConsumerWidget {
  const _FeedCard({
    required super.key,
    required this.item,
    required this.anchor,
    required this.strokeColor,
    required this.cardColor,
  });

  /// Held by the [_VisibleHomeValue] above while Home is hidden, so a post
  /// that arrives meanwhile neither rebuilds nor animates this card.
  final CatchUpEntry? item;
  final Color strokeColor, cardColor;
  final GlobalKey anchor;
  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final duoRoute =
        defaultTargetPlatform == TargetPlatform.iOS &&
        (FoldGeometry.of(context).strip != null ||
            context
                    .findAncestorWidgetOfExactType<
                      CenteredConversationColumn
                    >() !=
                null);
    void openDuoRoute(WidgetBuilder builder) {
      Navigator.of(context).push(CenteredConversationRoute(builder: builder));
    }

    final item = this.item;
    if (item == null) return const SizedBox.shrink();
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
    void openMessage(
      CatchUpEntry item, {
      bool focusComposer = false,
      String? selectedId,
    }) {
      final messageId = selectedId ?? item.messageId;
      final pane = ConversationPaneScope.maybeOf(context);
      final compactThread =
          item.threadId != null &&
          !usesConversationPanes(
            context,
            windowSize: MediaQuery.sizeOf(context),
          );
      Widget destination(BuildContext _) => ChannelDetailPage(
        channel: item.channel,
        initialMessageId: messageId,
        focusComposer: focusComposer,
        initialThreadRootId: item.threadId,
        initialThreadRouteBehavior: compactThread || duoRoute || pane == null
            ? InitialThreadRouteBehavior.replaceCurrentRoute
            : InitialThreadRouteBehavior.push,
      );
      if (duoRoute) {
        openDuoRoute(destination);
      } else if (compactThread) {
        Navigator.of(
          context,
        ).push(MaterialPageRoute<void>(builder: destination));
      } else {
        openConversationPane(context, messageId, destination, reopen: true);
      }
    }

    Widget reactionBubble(
      String channelId,
      NostrEvent event,
      Widget Function(double, TimelineMessage) child, {
      Widget Function(Widget)? wrapMessage,
      double avatarGutter = 0,
    }) => _VisibleHomeValue<List<NostrEvent>>(
      key: ValueKey((channelId, event.id)),
      initial: const [],
      equals: listEquals,
      read: (ref) => ref.watch(
        catchUpMessageAuxProvider((channelId: channelId, messageId: event.id)),
      ),
      builder: (aux) => HookConsumer(
        builder: (context, ref, _) {
          final hasEdit = aux.any((e) => e.kind == EventKind.streamMessageEdit);
          final events = hasEdit ? [event, ...aux] : const <NostrEvent>[];
          final authority = useEditAuthority(ref, events);
          final message =
              (hasEdit
                  ? formatTimeline(
                      events,
                      agentOwners: authority.owners,
                      relayPubkey: authority.relayKey,
                    ).where((m) => m.id == event.id).firstOrNull
                  : null) ??
              _originalMessage(event);
          return _ReactionBubble(
            live: catchUpMessageReactions(aux, event.id, viewer),
            wrapMessage: wrapMessage,
            avatarGutter: avatarGutter,
            strokeColor: strokeColor,
            channelId: channelId,
            message: message,
            onReact: reactTo(channelId, message),
            onActions: () {
              final channel = ref.read(channelByIdProvider(channelId));
              // Either source can hold the newest edit: the channel cache, or
              // Home's own history for this message. Format both together,
              // with edit authority, so Edit never seeds an older revision.
              final events = {
                for (final e in [
                  ...?ref.read(channelMessagesProvider(channelId)).value,
                  event,
                  ...aux,
                ])
                  e.id: e,
              }.values.toList();
              final authority = readEditAuthority(ref.read, events);
              final timeline = formatTimeline(
                events,
                currentPubkey: viewer,
                agentOwners: authority.owners,
                relayPubkey: authority.relayKey,
              );
              // A deletion may reach the channel cache before Home drops it.
              if (events.any(
                (e) =>
                    (e.kind == EventKind.deletion ||
                        e.kind == EventKind.nip29DeleteEvent) &&
                    e.tags.any(
                      (t) => t.length > 1 && t[0] == 'e' && t[1] == message.id,
                    ),
              )) {
                return;
              }
              // Forum kinds aren't timeline messages, so they keep Home's own
              // and, as on the forum page, can't be edited here.
              final resolved = timeline
                  .where((m) => m.id == message.id)
                  .firstOrNull;
              final selected = resolved ?? message;
              final reactions = ref.read(
                catchUpReactionsProvider((
                  channelId: channelId,
                  messageId: message.id,
                )),
              );
              showMessageActions(
                context: context,
                ref: ref,
                message: selected,
                onReply: () => openMessage(
                  item,
                  focusComposer: true,
                  selectedId: message.id,
                ),
                channelId: channelId,
                canManageMessage: readCanManageMessage(
                  ref,
                  message.pubkey,
                  viewer,
                ),
                canEdit: resolved != null,
                currentPubkey: viewer,
                isMember: channel?.isMember ?? false,
                isArchived: channel?.isArchived ?? false,
                reactions: reactions,
                allMessages: [
                  ...timeline,
                  if (!timeline.any((m) => m.id == message.id)) selected,
                ],
              );
            },
            selected: selected.value == message.id,
            onLanded: (completed) {
              if (context.mounted && entrance.value == completed) {
                entrance.value = null;
              }
            },
            entrance: entrance.value?.id == message.id ? entrance.value : null,
            child: (inset) => child(inset, message),
          );
        },
      ),
    );
    Widget senderAvatar(String author, {double size = 64}) {
      return ExcludeSemantics(
        child: Consumer(
          builder: (context, ref, _) {
            final profile = ref.watch(
              userCacheProvider.select((p) => p[author]),
            );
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
                artwork = AvatarImageContent(
                  imageUrl: poster,
                  fallback: fallback,
                );
              } else {
                artwork = ProgressiveAnimatedAvatar(
                  descriptor: descriptor!,
                  fallback: fallback,
                  preferPosterThumbnail: false,
                );
              }
              return SizedBox.square(
                dimension: size,
                child: Padding(
                  padding: const EdgeInsets.all(inset),
                  child: artwork,
                ),
              );
            }
            return AvatarImage(
              imageUrl: profile?.avatarUrl,
              radius: size / 2,
              isAgent: isAgent,
              backgroundColor: context.controlSurface,
              fallback: fallback,
            );
          },
        ),
      );
    }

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
          ref
              .read(channelsProvider.notifier)
              .hasCompleteUnreadWindow(item.channel.id) &&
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

    final cardShape = RoundedRectangleBorder(
      borderRadius: BorderRadius.circular(40),
    );

    final peers = item.channel.isDm
        ? item.channel.participantPubkeys
              .map((p) => p.toLowerCase())
              .where((p) => p != viewer?.toLowerCase())
              .toSet()
        : const <String>{};
    final groupAvatar =
        item.section == 'DMs' && item.threadId == null && peers.length > 1;
    final shownPeers = groupAvatar
        ? peers.take(peers.length > 4 ? 3 : 4).toList()
        : const <String>[];
    ref.read(userCacheProvider.notifier).requestLinked({
      item.author,
      ...shownPeers,
      ...item.channelMessages.map((event) => event.pubkey),
    });
    return Semantics(
      key: anchor,
      container: true,
      explicitChildNodes: true,
      onTap: () => openMessage(item),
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
              excludeFromSemantics: true,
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
                      : groupAvatar
                      ? ExcludeSemantics(
                          child: SizedBox.square(
                            dimension: 64,
                            child: FittedBox(
                              child: TypingAvatarCluster(
                                count: peers.length,
                                avatars: {
                                  for (final pk in shownPeers)
                                    pk: senderAvatar(
                                      pk,
                                      size: messageAvatarSize,
                                    ),
                                },
                              ),
                            ),
                          ),
                        )
                      : senderAvatar(item.author),
                  senderTitle: item.section == 'Mentions'
                      ? ref.watch(
                              userCacheProvider.select(
                                (p) => p[item.author]?.label,
                              ),
                            ) ??
                            shortPubkey(item.author)
                      : null,
                  source: item.source,
                  item: item,
                  reactionBubble: reactionBubble,
                  footer: _ReplyFooter(
                    onReact: reactTo(
                      item.channel.id,
                      _originalMessage(_recapEvent(item)),
                    ),
                    onReply: () => openMessage(item, focusComposer: true),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }
}

typedef _FeedRow = ({String id, String section});

final _feedIndexProvider = Provider(
  (ref) => {for (final item in ref.watch(catchUpFeedProvider)) item.id: item},
);
final _feedLayoutProvider = Provider(
  (ref) => _FeedLayout([
    for (final item in ref.watch(catchUpFeedProvider))
      (id: item.id, section: item.section),
  ]),
);

class _FeedLayout {
  const _FeedLayout(this.rows);
  final List<_FeedRow> rows;
  @override
  bool operator ==(Object other) =>
      other is _FeedLayout && listEquals(rows, other.rows);
  @override
  int get hashCode => Object.hashAll(rows);
}

class _SelectedEntry {
  const _SelectedEntry(this.entry);
  final CatchUpEntry? entry;
  @override
  bool operator ==(Object other) {
    if (other is! _SelectedEntry) return false;
    final a = entry, b = other.entry;
    if (a == null || b == null) return a == b;
    return identical(a, b) ||
        (a.id == b.id &&
            a.channel == b.channel &&
            a.messageId == b.messageId &&
            a.messageKind == b.messageKind &&
            a.replyHeadId == b.replyHeadId &&
            a.replyRootId == b.replyRootId &&
            a.threadId == b.threadId &&
            a.section == b.section &&
            a.source == b.source &&
            a.title == b.title &&
            a.message == b.message &&
            a.author == b.author &&
            a.kind == b.kind &&
            a.at == b.at &&
            _sameTags(a.tags, b.tags) &&
            mapEquals(a.marks, b.marks) &&
            a.channelMessages.length == b.channelMessages.length &&
            Iterable<int>.generate(a.channelMessages.length).every((i) {
              final x = a.channelMessages[i], y = b.channelMessages[i];
              return x.id == y.id &&
                  x.content == y.content &&
                  x.pubkey == y.pubkey &&
                  x.createdAt == y.createdAt &&
                  _sameTags(x.tags, y.tags);
            }));
  }

  @override
  int get hashCode => entry?.id.hashCode ?? 0;
}

bool _sameTags(List<List<String>> a, List<List<String>> b) =>
    identical(a, b) ||
    (a.length == b.length &&
        Iterable<int>.generate(a.length).every((i) => listEquals(a[i], b[i])));
