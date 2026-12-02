part of '../compose_bar.dart';

extension on ComposeBar {
  Future<void> _submitComposer({
    required BuildContext context,
    required WidgetRef ref,
    required _MarkdownEditingController controller,
    required String draftIdentity,
    required String draftKey,
    required ObjectRef<int> draftRevision,
    required GlobalKey sendSurfaceKey,
    required _MemberMentions Function() memberMentions,
    required List<MentionCandidate> Function(List<_ComposerMention>)
    restoredCandidates,
    required String? currentPubkey,
    required ValueNotifier<List<_PendingAttachment>> attachments,
    required List<CustomEmoji> customEmoji,
    required ValueNotifier<bool> isSending,
    required ValueNotifier<String?> uploadError,
    required ValueNotifier<int> uploadingCount,
    required ValueNotifier<double> uploadProgress,
    required ObjectRef<int> uploadGeneration,
    required ObjectRef<UploadCancellationToken?> activeUploadCancellation,
    required FocusNode focusNode,
    required VoidCallback clearComposer,
    required VoidCallback retry,
    required int? scheduledAt,
    required void Function(BuildContext) openScheduled,
  }) async {
    // A draft saved by an earlier Buzz yields to member names first.
    controller.settleLegacyMentions(memberMentions, complete: false);
    final submittedDraftRevision = draftRevision.value;
    final submittedGeneration = uploadGeneration.value;
    final config = ref.read(relayConfigProvider);
    bool ownsComposer() =>
        context.mounted &&
        uploadGeneration.value == submittedGeneration &&
        config.isSameCommunity(ref.read(relayConfigProvider)) &&
        _composerDraftIdentity(ref) == draftIdentity;
    bool current() =>
        ownsComposer() && draftRevision.value == submittedDraftRevision;
    bool retireSubmittedComposer(List<_PendingAttachment> submitted) {
      if (!ownsComposer()) return true;
      final unchanged = current();
      final submittedIds = submitted.map((media) => media.id).toSet();
      final retired = attachments.value
          .where((media) => submittedIds.contains(media.id))
          .toList();
      if (unchanged) {
        clearComposer();
      } else if (retired.isNotEmpty) {
        attachments.value = attachments.value
            .where((media) => !submittedIds.contains(media.id))
            .toList();
        draftRevision.value += 1;
      }
      unawaited(_deleteOwnedAttachments(retired));
      return unchanged;
    }

    final draftStore = ref.read(composeDraftsProvider.notifier);
    final source = draftStore.draftFor(draftKey);
    final queuedDraft = queuedPreparedDraft;
    final retained =
        queuedDraft?.message ??
        switch (source?.scheduledEvent) {
          final event? => (content: event.content, tags: event.tags),
          null => null,
        };
    final sender = scheduledAt == null && retained == null
        ? null
        : ref.read(sendMessageProvider);
    final queue = scheduledAt == null
        ? null
        : ref.read(scheduledQueueProvider.notifier);
    final draft = controller.text;
    final editorSnapshot = (
      text: draft,
      mentions: [for (final mention in controller.bindings) mention.toDraft()],
    );
    final mentions = controller.mentions;
    final code = controller._styledCodeRanges(draft);
    final submittedOrigin = ComposerSendOrigin.capture(sendSurfaceKey);
    final bindings = [
      for (final mention in editorSnapshot.mentions) mention.toJson(),
    ];
    Future<void> sendPrepared(
      PreparedComposerMessage message, {
      required String wireText,
    }) => ComposerSendOrigin.run(
      submittedOrigin,
      () => soloChannel == null
          ? sender!.publishPrepared(
              channelId: channelId,
              content: message.content,
              tags: message.tags,
            )
          : ComposerSendOrigin.withDraft(
              draft,
              bindings,
              wireText,
              () => ComposerSendOrigin.withPreparedTags(
                message.tags,
                () => onSend(
                  message.content,
                  readMentionTags(message.tags).mentions,
                ),
              ),
            ),
    );
    final cleanupStoredDraft = ref
        .read(composeDraftsProvider.notifier)
        .cleanupAfterSend(draftKey);
    // Resolved before any await: see
    // `_reportSendCancelledByCommunitySwitch`.
    final messenger = ScaffoldMessenger.maybeOf(context);

    if (retained != null &&
        source?.revisionToken == null &&
        draft == (queuedDraft?.text ?? source?.text) &&
        attachments.value.isEmpty &&
        listEquals(
          editorSnapshot.mentions,
          queuedDraft?.bindings ?? source?.mentions,
        )) {
      isSending.value = true;
      try {
        if (scheduledAt == null) {
          await sendPrepared(retained, wireText: retained.content);
          if (current()) {
            clearComposer();
          } else {
            cleanupStoredDraft();
          }
        } else {
          await queue!.create(
            text: retained.content,
            tags: retained.tags,
            seconds: scheduledAt,
            source: source,
            composer: editorSnapshot,
            onConfirmed: () => retireSubmittedComposer(const []),
          );
          if (context.mounted &&
              config.isSameCommunity(ref.read(relayConfigProvider))) {
            showBuzzToast(
              context,
              'Message scheduled',
              kind: ToastKind.success,
            );
          }
        }
      } catch (error) {
        if (context.mounted &&
            config.isSameCommunity(ref.read(relayConfigProvider))) {
          showBuzzToast(
            context,
            error is ScheduledFailure
                ? error.message
                : scheduledAt == null
                ? _sendFailureMessage(error)
                : 'Couldn’t confirm delivery. Check Scheduled before retrying.',
            kind: ToastKind.error,
          );
        }
      } finally {
        if (context.mounted &&
            config.isSameCommunity(ref.read(relayConfigProvider))) {
          isSending.value = false;
        }
      }
      return;
    }

    final oldTags = readMentionTags(retained?.tags ?? const []);
    final originalReferences = oldTags.references.toSet();
    final displayReferences = originalReferences.difference(
      oldTags.mentions.toSet(),
    );
    final displayOnly = {
      if (retained != null)
        for (final link in mentionIdentityLinks(retained.content))
          if (!oldTags.mentions.contains(link.pubkey) &&
              !originalReferences.contains(link.pubkey))
            link.pubkey,
    };
    final candidates = restoredCandidates(mentions);
    final candidateKeys = candidates
        .map((entry) => entry.pubkey.toLowerCase())
        .toSet();
    final explicitCandidates = [
      ...candidates,
      for (final chip in mentions)
        if (!candidateKeys.contains(chip.pubkey) &&
            (originalReferences.contains(chip.pubkey) ||
                displayOnly.contains(chip.pubkey)))
          MentionCandidate(pubkey: chip.pubkey, displayName: chip.label(draft)),
    ];
    // The recipients: every chip, then typed names the fallback resolves.
    final List<MentionCandidate> selectedMentions;
    final Map<int, int> nameEnds;
    try {
      (recipients: selectedMentions, :nameEnds) = _resolveComposerMentions(
        draft,
        mentions,
        mentionsInvalid: controller.mentionsInvalid,
        members: memberMentions(),
        code: code,
        restoredCandidates: explicitCandidates,
      );
    } on FormatException catch (error) {
      messenger?.showFeedbackSnackBar(
        SnackBar(content: Text(error.message)),
        kind: ToastKind.error,
      );
      return;
    }
    // Namesakes of different keys are told apart on the wire; the
    // composer itself never showed the key.
    final text = _qualifiedMentionContent(
      draft,
      mentions,
      nameEnds: nameEnds,
      displayOnly: displayOnly,
    ).trim();
    Future<void> sendWithOrigin(
      String content,
      List<String> mentionPubkeys, {
      List<List<String>> mediaTags = const [],
    }) async {
      if (retained == null) {
        await ComposerSendOrigin.run(
          submittedOrigin,
          () => ComposerSendOrigin.withDraft(
            draft,
            bindings,
            text,
            () => onSend(content, mentionPubkeys, mediaTags: mediaTags),
          ),
        );
        return;
      }
      final tags = await _prepareRecoveredOrNew(
        sender!,
        retained,
        content,
        mentionPubkeys,
        mediaTags,
        schedulingChannel ?? soloChannel,
        channelId,
        threadHeadId,
        rootId,
      );
      await sendPrepared((content: content, tags: tags), wireText: text);
    }

    final outsideScan = selectedMentions
        .where(
          (mention) =>
              !displayReferences.contains(mention.pubkey.toLowerCase()) &&
              !displayOnly.contains(mention.pubkey.toLowerCase()),
        )
        .toList();
    final outgoing = _OutgoingMentions(outsideScan);
    outgoing.demote(
      selectedMentions
          .map((mention) => mention.pubkey.toLowerCase())
          .where(displayReferences.contains),
    );
    for (final mention in selectedMentions) {
      final key = mention.pubkey.toLowerCase();
      if (originalReferences.contains(key) && oldTags.mentions.contains(key)) {
        outgoing.referenceTags.add(['mention', key]);
      }
    }
    // Read before any await. These actions belong to this community and
    // refuse to run after a switch, so an Invite answered after a switch
    // cannot add people in the new community.
    final channelActions = ref.read(channelActionsProvider);
    final _NonMemberMentionScan scan;
    try {
      scan = draftMembers != null
          ? _NonMemberMentionScan(
              channelId: channelId,
              outside: outsideScan
                  .where(
                    (candidate) => !draftMembers!.any(
                      (member) => member.pubkey == candidate.pubkey,
                    ),
                  )
                  .toList(),
              canAddMembers: false,
              isDm: true,
            )
          : await _scanNonMemberMentions(
              ref,
              channelId: channelId,
              selectedMentions: outsideScan,
              currentPubkey: currentPubkey,
            );
    } catch (_) {
      // Nothing was sent and the draft is untouched, so Retry sends it again.
      if (context.mounted) {
        showBuzzToast(
          context,
          'Not sent. Couldn’t check members.',
          kind: ToastKind.error,
          onRetry: retry,
        );
      }
      return;
    }

    // Mentioning anyone outside the channel, person or agent, prompts
    // "Invite" / "Do nothing" (portable mention rules, section 7). Nobody
    // can be added to a DM, so a DM sends them as references without asking.
    if (scan.outside.isNotEmpty && scan.isDm) {
      outgoing.resolveOutsideChoice(
        _NonMemberMentionChoice.sendWithoutInviting,
        scan.outside,
      );
    } else if (scan.outside.isNotEmpty) {
      if (!context.mounted) return;
      final choice = await _promptNonMemberMention(
        context,
        names: [for (final candidate in scan.outside) candidate.label],
        canInvite: scan.canAddMembers,
      );
      if (choice == null) return; // Dismissed — keep the draft, send nothing.
      outgoing.resolveOutsideChoice(choice, scan.outside);
    }

    final queuedAttachments = List<_PendingAttachment>.of(attachments.value);

    // An add that was refused doesn't block the message: it is reported and
    // the un-added mentions are demoted to reference tags so the send lands.
    Future<void> addMentionedNonMembers() => outgoing.addNonMembers(
      channelActions,
      scan: scan,
      messenger: messenger,
    );

    if (!ownsComposer()) {
      if (context.mounted) _reportSendCancelledByCommunitySwitch(messenger);
      return;
    }
    // Another submission may have finished the same asynchronous checks.
    if (isSending.value || (scheduledAt != null && !current())) {
      return;
    }
    isSending.value = true;
    try {
      if (scheduledAt != null) {
        final cancellation = UploadCancellationToken();
        activeUploadCancellation.value = cancellation;
        try {
          final uploadService = ref.read(mediaUploadServiceProvider);
          final uploaded = <BlobDescriptor>[];
          for (final attachment in queuedAttachments) {
            if (attachment.gif != null) continue;
            uploaded.add(
              await _uploadPendingAttachment(
                uploadService,
                attachment,
                cancellationToken: cancellation,
              ),
            );
            if (!current()) return;
          }
          await addMentionedNonMembers();
          if (!current()) return;
          final payload = _ComposeDraftPayload.fromDraft(
            text: _withGifMarkdown(text, queuedAttachments),
            attachments: uploaded,
            customEmoji: customEmoji,
          );
          final tags = await _prepareRecoveredOrNew(
            sender!,
            retained,
            payload.content,
            outgoing.pubkeys,
            [...payload.mediaTags, ...outgoing.referenceTags],
            schedulingChannel,
            channelId,
            threadHeadId,
            rootId,
          );
          if (!current()) return;
          await queue!.create(
            text: payload.content,
            tags: tags,
            seconds: scheduledAt,
            source: source,
            composer: editorSnapshot,
            onConfirmed: () => retireSubmittedComposer(queuedAttachments),
          );
          if (!context.mounted ||
              !config.isSameCommunity(ref.read(relayConfigProvider))) {
            return;
          }
          if (!context.mounted) return;
          messenger?.showFeedbackSnackBar(
            SnackBar(
              content: const Text('Message scheduled'),
              action: SnackBarAction(
                label: 'View scheduled messages',
                onPressed: () {
                  if (context.mounted) {
                    messenger.removeCurrentSnackBar();
                    openScheduled(context);
                  }
                },
              ),
            ),
            kind: ToastKind.success,
          );
        } catch (error) {
          if (!context.mounted ||
              !config.isSameCommunity(ref.read(relayConfigProvider))) {
            return;
          }
          final pending = ref
              .read(scheduledQueueProvider)
              .pending
              .values
              .any(
                (op) =>
                    op.action == 'create' &&
                    op.draftKey == draftKey &&
                    !op.refused,
              );
          messenger?.showFeedbackSnackBar(
            SnackBar(
              content: Text(
                pending
                    ? 'Scheduling unconfirmed. Retry in Scheduled.'
                    : error is ScheduledFailure
                    ? error.message
                    : 'Couldn’t schedule message.',
              ),
              action: pending
                  ? SnackBarAction(
                      label: 'View scheduled messages',
                      onPressed: () {
                        if (context.mounted) {
                          messenger.removeCurrentSnackBar();
                          openScheduled(context);
                        }
                      },
                    )
                  : null,
            ),
            kind: ToastKind.error,
          );
        } finally {
          if (context.mounted &&
              activeUploadCancellation.value == cancellation) {
            activeUploadCancellation.value = null;
          }
        }
        return;
      }
      if (queuedAttachments.isEmpty) {
        if (!context.mounted) return;
        await _sendTextOnlyDraft(
          context: context,
          controller: controller,
          draftRevision: draftRevision,
          submittedDraftRevision: submittedDraftRevision,
          cleanupStoredDraft: cleanupStoredDraft,
          focusNode: focusNode,
          clearComposer: clearComposer,
          addMentionedNonMembers: addMentionedNonMembers,
          payload: _ComposeDraftPayload.fromDraft(
            text: text,
            attachments: const [],
            customEmoji: customEmoji,
          ),
          outgoing: outgoing,
          onSend: sendWithOrigin,
          messenger: messenger,
        );
        return;
      }

      final draftText = controller.value;
      final draftAttachments = List<_PendingAttachment>.of(attachments.value);
      final draftMentions = controller.bindings;
      final draftMentionsInvalid = controller.mentionsInvalid;
      if (queuedEditText == null) clearComposer();
      final clearedDraftRevision = draftRevision.value;
      uploadingCount.value += 1;
      uploadProgress.value = 0;
      isSending.value = false;
      final queueGeneration = uploadGeneration.value;
      final cancellation = UploadCancellationToken();
      final uploadService = ref.read(mediaUploadServiceProvider);
      activeUploadCancellation.value = cancellation;
      unawaited(() async {
        var retainedForRetry = false;
        try {
          final uploaded = <BlobDescriptor>[];
          for (var index = 0; index < queuedAttachments.length; index++) {
            final attachment = queuedAttachments[index];
            if (attachment.gif != null) continue;
            final descriptor = await _uploadPendingAttachment(
              uploadService,
              attachment,
              onProgress: (progress) {
                if (context.mounted) {
                  uploadProgress.value =
                      (index + progress) / queuedAttachments.length;
                }
              },
              cancellationToken: cancellation,
            );
            if (queueGeneration != uploadGeneration.value) return;
            uploaded.add(descriptor);
            if (context.mounted) {
              uploadProgress.value = (index + 1) / queuedAttachments.length;
            }
          }
          final payload = _ComposeDraftPayload.fromDraft(
            text: _withGifMarkdown(text, queuedAttachments),
            attachments: uploaded,
            customEmoji: customEmoji,
          );
          if (queueGeneration != uploadGeneration.value) return;
          await addMentionedNonMembers();
          if (queueGeneration != uploadGeneration.value) return;
          await sendWithOrigin(
            payload.content,
            outgoing.pubkeys,
            mediaTags: [...payload.mediaTags, ...outgoing.referenceTags],
          );
          _reportSentGifs(queuedAttachments);
        } catch (error) {
          if (cancellation.isCancelled) return;
          if (context.mounted) uploadError.value = _formatUploadError(error);
          if (context.mounted &&
              queueGeneration == uploadGeneration.value &&
              draftRevision.value == clearedDraftRevision) {
            attachments.value = draftAttachments;
            retainedForRetry = true;
            controller.replaceDraft(
              draftText,
              mentions: draftMentions,
              mentionsInvalid: draftMentionsInvalid,
            );
            focusNode.requestFocus();
          }
        } finally {
          if (!retainedForRetry) {
            await _deleteOwnedAttachments(queuedAttachments);
          }
          if (activeUploadCancellation.value == cancellation) {
            activeUploadCancellation.value = null;
          }
          if (context.mounted && queueGeneration == uploadGeneration.value) {
            uploadingCount.value = math.max(0, uploadingCount.value - 1);
          }
        }
      }());
    } finally {
      if (ownsComposer() && isSending.value) isSending.value = false;
    }
  }
}

class _ScheduledComposerMenu extends StatelessWidget {
  const _ScheduledComposerMenu({
    required this.onSchedule,
    required this.onView,
  });
  final VoidCallback? onSchedule;
  final VoidCallback onView;

  @override
  Widget build(BuildContext context) => PopupMenuButton<bool>(
    tooltip: 'Message delivery options',
    icon: const Icon(BuzzIcons.calendarClock),
    onSelected: (schedule) => schedule ? onSchedule?.call() : onView(),
    itemBuilder: (_) => [
      PopupMenuItem(
        value: true,
        enabled: onSchedule != null,
        child: const Text('Schedule message'),
      ),
      const PopupMenuItem(value: false, child: Text('View scheduled messages')),
    ],
  );
}

Future<List<List<String>>> _prepareRecoveredOrNew(
  SendMessage sender,
  PreparedComposerMessage? retained,
  String text,
  List<String> mentions,
  List<List<String>> mediaTags,
  Channel? channel,
  String channelId,
  String? parentId,
  String? rootId,
) async {
  if (retained != null &&
      retained.content == text &&
      mentions.isEmpty &&
      mediaTags.isEmpty) {
    return retained.tags;
  }
  final tags = await sender.prepareTags(
    channelId: channelId,
    content: text,
    parentEventId: parentId,
    rootEventId: rootId,
    mentionPubkeys: mentions,
    channel: channel,
    mediaTags: mediaTags,
  );
  if (retained == null) return tags;
  return [
    for (final tag in retained.tags)
      if (const {'h', 'e', 'broadcast'}.contains(tag.firstOrNull)) tag,
    ..._recoveredRecipientTags(
      tags,
      retained.tags,
      mentions,
      isDm: channel?.isDm == true,
    ).where((tag) => !const {'h', 'e'}.contains(tag.firstOrNull)),
    for (final tag in retainedScheduledMedia(retained.tags, text))
      if (!tags.any(
        (prepared) =>
            listEquals(prepared, tag) ||
            (tag[0] == 'emoji' &&
                prepared.length > 1 &&
                prepared[0] == 'emoji' &&
                prepared[1] == tag[1]),
      ))
        tag,
  ];
}

/// An unrelated edit must not promote an original display reference to a
/// notification, including p-tags added implicitly by ordinary DM preparation.
Iterable<List<String>> _recoveredRecipientTags(
  List<List<String>> tags,
  List<List<String>> original,
  List<String> selected, {
  required bool isDm,
}) {
  final previous = readMentionTags(original);
  return tags.where(
    (tag) =>
        tag.firstOrNull != 'p' ||
        ((!previous.references.contains(tag[1]) ||
                previous.mentions.contains(tag[1])) &&
            (!isDm ||
                selected.contains(tag[1]) ||
                previous.mentions.contains(tag[1]))),
  );
}
