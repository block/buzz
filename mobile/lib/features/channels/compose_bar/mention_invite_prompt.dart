part of '../compose_bar.dart';

/// How long the mention prompt waits on an add before giving up on it.
const _inviteTimeout = Duration(seconds: 15);

/// Ask whether to invite mentioned identities who aren't members, or send
/// without inviting them. Mirrors desktop's `NonMemberMentionDialog`.
/// [canInvite] false (a private channel the sender doesn't own/administer, or
/// a DM nobody can join) drops the Invite action: the relay rejects that add,
/// so offering it would only produce an error. In a DM [names] are agents,
/// which can read its earlier messages once they join.
///
/// With [invite], Invite runs it while the prompt stays open and nothing can
/// close it, so the draft stays as it was sent until the relay answers. A
/// refusal, or no answer within [_inviteTimeout], closes the prompt with no
/// choice and says why through [messenger]: the draft stays, sending nothing.
/// [invite] asks its `mayPublish` right before the add goes out; it answers
/// false once the prompt has stopped waiting, so a late add never leaves.
Future<_NonMemberMentionChoice?> _promptNonMemberMention(
  BuildContext context, {
  required List<String> names,
  required bool canInvite,
  bool isDm = false,
  Future<void> Function(Future<bool> Function() mayPublish)? invite,
  ScaffoldMessengerState? messenger,
}) {
  final one = names.length == 1;
  final verb = one ? 'is' : 'are';
  final place = isDm ? 'DM' : 'conversation';
  final outcome = switch ((canInvite, isDm)) {
    (true, true) =>
      one
          ? 'Invite it to the DM, where it can read earlier messages, or send '
                'without inviting it.'
          : 'Invite them to the DM, where they can read earlier messages, or '
                'send without inviting them.',
    (true, false) => 'Invite them, or send without inviting them.',
    (false, true) =>
      'You can’t add agents to this DM. You can still send without inviting '
          'them.',
    (false, false) =>
      '$privateChannelAddDeniedMessage You can still send without inviting '
          'them.',
  };
  return showBuzzDialog<_NonMemberMentionChoice>(
    context: context,
    builder: (_) => _NonMemberMentionPrompt(
      title: 'Mention ${isDm ? 'agents' : 'people'} outside this $place?',
      message: '${names.join(', ')} $verb not in this $place. $outcome',
      canInvite: canInvite,
      invite: invite,
      messenger: messenger,
    ),
  );
}

class _NonMemberMentionPrompt extends HookWidget {
  const _NonMemberMentionPrompt({
    required this.title,
    required this.message,
    required this.canInvite,
    required this.invite,
    required this.messenger,
  });

  final String title;
  final String message;
  final bool canInvite;
  final Future<void> Function(Future<bool> Function() mayPublish)? invite;
  final ScaffoldMessengerState? messenger;

  @override
  Widget build(BuildContext context) {
    final inviting = useState(false);
    // Whether this prompt still waits for its add; once false, an add still
    // queued (for example behind the rate limit) is never sent.
    final wanted = useRef(true);
    useEffect(
      () =>
          () => wanted.value = false,
      const [],
    );

    void report(String text) => messenger?.showFeedbackSnackBar(
      SnackBar(content: Text(text)),
      kind: ToastKind.error,
    );

    // Closes this prompt's own route. Covered by another page (a
    // notification, a share), it is removed with no choice instead, so
    // nothing sends behind that page and the draft stays.
    bool close([_NonMemberMentionChoice? choice]) {
      if (!context.mounted) return false;
      final route = ModalRoute.of(context);
      if (route == null || !route.isActive) return false;
      final navigator = Navigator.of(context);
      if (route.isCurrent) {
        navigator.pop(choice);
        return true;
      }
      navigator.removeRoute(route);
      return false;
    }

    Future<void> runInvite(
      Future<void> Function(Future<bool> Function()) invite,
    ) async {
      if (inviting.value) return;
      inviting.value = true;
      String? failure;
      try {
        await invite(() async => wanted.value).timeout(_inviteTimeout);
      } on ActiveCommunityChangedError {
        _reportSendCancelledByCommunitySwitch(messenger);
        failure = '';
      } on TimeoutException {
        failure = 'Not sent. The invite didn’t finish in time. Try again.';
      } catch (error) {
        failure = _sendFailureMessage(error);
      } finally {
        wanted.value = false;
      }
      if (!context.mounted) return;
      inviting.value = false;
      if (failure == null) {
        if (!close(_NonMemberMentionChoice.invite)) {
          report('Added to the DM. Not sent.');
        }
        return;
      }
      if (failure.isNotEmpty) report(failure);
      close();
    }

    final busy = inviting.value;
    return PopScope(
      // Back, the barrier and the back gesture can't close it mid-invite: the
      // add may already have landed, and the draft it was sent for must stay.
      canPop: !busy,
      child: AlertDialog(
        title: Text(title),
        content: Text(message),
        actions: [
          TextButton(
            onPressed: busy
                ? null
                : () => close(_NonMemberMentionChoice.sendWithoutInviting),
            child: Text(canInvite ? 'Do nothing' : 'Send anyway'),
          ),
          if (canInvite)
            TextButton(
              onPressed: busy
                  ? null
                  : switch (invite) {
                      final invite? => () => unawaited(runInvite(invite)),
                      null => () => close(_NonMemberMentionChoice.invite),
                    },
              child: Semantics(
                liveRegion: true,
                child: Text(busy ? 'Inviting…' : 'Invite'),
              ),
            ),
        ],
      ),
    );
  }
}

/// Checks [selectedMentions] against the channel and asks about anyone
/// outside it, resolving [outgoing]. Null when the send stops: the check
/// failed (offering [retry]), the composer closed, [draftChanged] says the
/// draft moved on, or the prompt was dismissed. [onScanned] runs once the
/// check is done, before any prompt.
Future<_NonMemberMentionScan?> _checkOutsideMentions(
  BuildContext context,
  WidgetRef ref, {
  required String channelId,
  required List<MentionCandidate> selectedMentions,
  required String? currentPubkey,
  required List<ChannelMember>? draftMembers,
  required bool queuesOffline,
  required _OutgoingMentions outgoing,
  required ChannelActions channelActions,
  required bool Function() draftChanged,
  required ScaffoldMessengerState? messenger,
  required Future<void> Function() retry,
  required VoidCallback onScanned,
}) async {
  final _NonMemberMentionScan scan;
  try {
    scan = await _scanNonMemberMentions(
      ref,
      channelId: channelId,
      selectedMentions: selectedMentions,
      currentPubkey: currentPubkey,
      draftMembers: draftMembers,
      queuesOffline: queuesOffline,
    );
  } catch (error) {
    if (context.mounted) _reportScanFailed(context, error, retry: retry);
    return null;
  }
  onScanned();
  // The scan can wait on the network. A draft changed meanwhile is kept
  // unsent, so no prompt below can act on content that's gone.
  if (!context.mounted) return null;
  if (draftChanged()) {
    _reportDraftChanged(messenger, outgoing);
    return null;
  }

  // Anyone outside the channel prompts "Invite" / "Do nothing" (portable
  // mention rules, section 7). A DM asks only about agents.
  final asked = scan.asked;
  outgoing.demote([
    for (final candidate in scan.outside)
      if (!asked.contains(candidate)) candidate.pubkey,
  ]);
  if (asked.isEmpty) return scan;
  final choice = await _promptNonMemberMention(
    context,
    names: [for (final candidate in asked) candidate.label],
    canInvite: scan.canAddMembers,
    isDm: scan.isDm,
    invite: scan.isDm && scan.canAddMembers
        ? (mayPublish) => outgoing.inviteToDm(channelActions, scan, mayPublish)
        : null,
    messenger: messenger,
  );
  if (choice == null) return null; // Dismissed: keep the draft, send nothing.
  if (draftChanged()) {
    _reportDraftChanged(messenger, outgoing);
    return null;
  }
  outgoing.resolveOutsideChoice(choice, asked);
  return scan;
}
