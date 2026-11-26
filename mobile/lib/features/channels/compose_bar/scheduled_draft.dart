part of '../compose_bar.dart';

/// Rebuilds editable mention chips before Activity can cancel the schedule.
Future<ComposeDraft> recoverScheduledDraft(
  WidgetRef ref,
  ScheduledMessage row,
  ScheduledRelay relay,
) async {
  final event = row.event;
  checkScheduledDraftPayload(event);
  final tagged = mentionedPubkeysFromTags(event.tags);
  final parent = parseThreadReference(event.tags).parentId;
  var text = event.content;
  var bindings = const <ComposeDraftMention>[];
  if (tagged.isNotEmpty || mentionIdentityLinks(text).isNotEmpty) {
    final channelId = row.channelId;
    final profileStore = ref.read(userCacheProvider.notifier);
    final channel = ref.read(channelByIdProvider(channelId));
    final owner = relay.pubkey;
    final List<ChannelMember> roster;
    try {
      roster = await ref
          .read(channelMembersProvider(channelId).future)
          .timeout(const Duration(seconds: 8));
    } catch (_) {
      throw const ScheduledFailure(
        'Couldn’t load the original mentions. This message is still scheduled.',
      );
    }
    if (!ref.context.mounted ||
        !identical(relay, ref.read(scheduledRelayProvider))) {
      throw const ScheduledFailure('The active community changed.');
    }
    final fromRoster = {
      for (final member in roster)
        if (member.displayName case final name? when name.trim().isNotEmpty)
          member.pubkey.toLowerCase(): name,
    };
    final explicit = {
      for (final match in _qualifiedScheduledMention.allMatches(text))
        if (tagged.contains(match[2]!.toLowerCase()))
          match[2]!.toLowerCase(): match[1]!,
    };
    final identityNames = ref.read(userCacheProvider);
    final missing = tagged
        .where(
          (key) =>
              !fromRoster.containsKey(key) &&
              !explicit.containsKey(key) &&
              identityNames[key]?.displayName == null,
        )
        .toList();
    if (missing.isNotEmpty) {
      try {
        await profileStore.preload(missing).timeout(const Duration(seconds: 5));
      } catch (_) {
        throw const ScheduledFailure(
          'Couldn’t load the original mentions. This message is still scheduled.',
        );
      }
    }
    if (!ref.context.mounted ||
        !identical(relay, ref.read(scheduledRelayProvider))) {
      throw const ScheduledFailure('The active community changed.');
    }
    final profiles = ref.read(userCacheProvider);
    final directory = ref.read(agentDirectoryDisplayNamesProvider);
    final names = <String, String>{
      for (final key in tagged)
        if ((explicit[key] ??
                fromRoster[key] ??
                profiles[key]?.displayName ??
                directory[key])
            case final name? when name.trim().isNotEmpty)
          key: name,
    };
    final controller = _MarkdownEditingController(portableProse: true);
    try {
      final parsed = _editedMessageDraft(
        TimelineMessage(
          id: event.id,
          pubkey: event.pubkey,
          createdAt: event.createdAt,
          content: event.content,
          tags: event.tags,
          mentionPubkeys: tagged.toList(),
        ),
        names: names,
        agentPubkeys: ref.read(agentMentionPubkeysProvider(channelId)),
        members: const [],
        code: controller._styledCodeRanges(event.content),
      );
      final chips = controller._inProse(parsed.text, parsed.mentions);
      final dmRecipients = channel?.isDm == true
          ? dmParticipantPubkeys(
              channel!,
              roster,
            ).where((key) => key != owner).toSet()
          : const <String>{};
      final original = readMentionTags(event.tags);
      final requiredKeys = {
        ...original.references,
        ...original.mentions.where((key) => !dmRecipients.contains(key)),
      };
      if (!chips.map((chip) => chip.pubkey).toSet().containsAll(requiredKeys)) {
        throw const ScheduledFailure(
          'Mobile couldn’t restore the exact mentions in this message. It is still scheduled.',
        );
      }
      text = parsed.text;
      bindings = chips.map((chip) => chip.toDraft()).toList();
    } finally {
      controller.dispose();
    }
  }
  return ComposeDraft(
    key: composeDraftKey(row.channelId, threadHeadId: parent),
    channelId: row.channelId,
    threadHeadId: parent,
    text: text,
    mentions: bindings,
    scheduledEvent: event,
    updatedAt: relay.now().millisecondsSinceEpoch ~/ 1000,
  );
}

final _qualifiedScheduledMention = RegExp(
  r'@([\p{L}\p{N}_. -]{1,64}) \(([0-9a-fA-F]{64})\)',
  unicode: true,
);
