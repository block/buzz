part of 'me_page.dart';

/// Opens the New chat draft, first offering to resume or discard a creation
/// that was interrupted before it finished.
Future<void> _openNewMeChat(BuildContext context, WidgetRef ref) =>
    _openMeChatDraft(context, ref);

/// Draft key of the New chat composer, which a share to the plain Buzz icon
/// fills.
const newSoloComposerKey = 'new-solo';

/// Opens the New chat draft with its composer focused, for a share that
/// starts a new Solo chat.
Future<void> openNewSoloChat(BuildContext context, WidgetRef ref) =>
    _openMeChatDraft(context, ref, focusComposer: true);

/// Opens a New chat draft that starts from a message, like desktop's Start
/// Solo chat. The composer is seeded with the message's link when its channel
/// is open to the agent, else with the message quoted. Each source message
/// keeps its own unsent draft, so starting again returns to what was left.
Future<void> openSoloChatFromMessage(
  BuildContext context,
  WidgetRef ref, {
  required Channel? channel,
  required String channelId,
  required String messageId,
  required String? threadRootId,
  required String content,
}) {
  final key = soloChatSeedDraftKey(messageId);
  final drafts = ref.read(composeDraftsProvider.notifier);
  if (drafts.draftFor(key) == null) {
    drafts.save(
      key: key,
      channelId: key,
      text: soloChatSeed(
        linkable:
            channel != null &&
            (channel.isStream || channel.isForum) &&
            !channel.isPrivate,
        channelId: channelId,
        messageId: messageId,
        threadRootId: threadRootId,
        content: content,
      ),
    );
  }
  return _openMeChatDraft(context, ref, composerKey: key, focusComposer: true);
}

Future<void> _openMeChatDraft(
  BuildContext context,
  WidgetRef ref, {
  String composerKey = newSoloComposerKey,
  bool focusComposer = false,
}) async {
  final initialSync = ref.read(meSyncProvider);
  final unfinished = MeChatCreation.pending(initialSync);
  if (unfinished != null) {
    final resume = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('Unfinished chat'),
        content: Text(
          'Resume “${unfinished.name}”, or discard its setup to start another chat. Any conversation and messages already created are kept in Home or Solo.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Later'),
          ),
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('Discard setup'),
          ),
          TextButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Resume'),
          ),
        ],
      ),
    );
    if (resume == null || !context.mounted) return;
    if (!resume) {
      await unfinished.discard(initialSync);
      ref.invalidate(channelsProvider);
    }
  }
  if (!context.mounted) return;
  await Navigator.of(context).push<void>(
    MaterialPageRoute(
      builder: (_) =>
          _MeChatDraft(composerKey: composerKey, focusComposer: focusComposer),
    ),
  );
}

Future<Channel> _createMeChat(
  WidgetRef ref,
  MeSync sync,
  String channelId,
  String name,
  String assistant,
  String? project, {
  String? initialContent,
  List<List<String>> initialMediaTags = const [],
}) async {
  sync = _currentMeSync(ref, sync);
  final container = ProviderScope.containerOf(ref.context, listen: false);
  final messenger = ScaffoldMessenger.maybeOf(ref.context);
  final pending = MeChatCreation.pending(sync);
  final initialMessage = initialContent == null
      ? null
      : pending?.initialMessage ??
            NostrEvent.fromJson(
              signNostrEvent(
                kind: EventKind.streamMessage,
                content: initialContent,
                tags: [
                  ['h', channelId],
                  ['p', assistant],
                  ...initialMediaTags,
                ],
                secretKey: sync.privateHex,
              ).toMap(),
            );
  // Desktop's unified record can arrive mid-creation and owns filings then.
  String? filing() =>
      ref.read(channelSectionsProvider).editable ? project : null;
  final intent = MeChatCreation(
    channelId,
    name,
    assistant,
    project: project,
    initialMessage: initialMessage,
  );
  await intent.save(sync);
  final actions = ref.read(channelActionsProvider);
  final preflight = await Future.wait<Object?>([
    isOwnedMeAssistant(sync, assistant),
    sync.head(),
    actions.findJoinedChannel(channelId),
  ]);
  final owned = preflight[0] as bool;
  sync.check();
  if (!owned) {
    throw StateError('This agent is no longer available.');
  }
  final head = preflight[1] as NostrEvent?;
  (head == null ? const MeGroups() : sync.decode(head))
      .place(channelId, group: filing())
      .encode(sync.community);
  var filedInLegacy = false;
  MeGroups placeChat(MeGroups current) {
    final group = filing();
    filedInLegacy = group != null;
    return current.place(channelId, group: group);
  }

  return intent.complete<Channel>(
    sync,
    rememberWorkspace: () async {
      if (project != null &&
          !filedInLegacy &&
          !container.read(channelSectionsProvider).editable &&
          container.read(channelSectionsProvider).supportsFiling) {
        sync.check();
        await container
            .read(channelSectionsProvider.notifier)
            .rememberFiling(channelId, project);
      }
    },
    onWorkspacePending: (_) {
      if (messenger?.mounted == true && !sync.disposed) {
        messenger!.showFeedbackSnackBar(
          const SnackBar(
            content: Text(
              'Message sent. Resume chat setup to finish saving its workspace.',
            ),
          ),
          kind: ToastKind.error,
        );
      }
    },
    findChannel: () async => preflight[2] as Channel?,
    createChannel: () => actions.createChannel(
      channelId: channelId,
      name: name,
      channelType: 'stream',
      visibility: 'private',
      labels: const ['buzz.solo'],
      waitForChannelList: false,
    ),
    hasAgent: () async {
      ref.invalidate(channelMembersProvider(channelId));
      final members = await ref.read(channelMembersProvider(channelId).future);
      return members.any((m) => m.pubkey == assistant);
    },
    addAgent: () =>
        actions.addMembers(channelId: channelId, pubkeys: [assistant]),
    isPlaced: () async {
      final latest = await sync.head();
      if (latest == null) return false;
      final groups = sync.decode(latest);
      final group = filing();
      filedInLegacy =
          project != null && groups.assignments[channelId] == project;
      return groups.channels.contains(channelId) &&
          (group == null || groups.assignments[channelId] == group);
    },
    // The chat is still created; only a filing desktop now owns is dropped.
    place: () async {
      bool mayFile() => ref.read(channelSectionsProvider).editable;
      try {
        await sync.update(placeChat, mayFile: mayFile);
      } on MeFilingClosed {
        // The lock landed mid-send. Place the chat without the filing.
        await sync.update(placeChat, mayFile: mayFile);
      }
    },
  );
}
