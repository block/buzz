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
Future<_NonMemberMentionChoice?> _promptNonMemberMention(
  BuildContext context, {
  required List<String> names,
  required bool canInvite,
  bool isDm = false,
  Future<void> Function()? invite,
  ScaffoldMessengerState? messenger,
}) {
  final one = names.length == 1;
  final verb = one ? 'is' : 'are';
  final place = isDm ? 'DM' : 'channel';
  final outcome = switch ((canInvite, isDm)) {
    (true, true) =>
      one
          ? 'Invite it to the DM, where it can read earlier messages, or send '
                'without inviting it.'
          : 'Invite them to the DM, where they can read earlier messages, or '
                'send without inviting them.',
    (true, false) =>
      'Invite them to the channel, or send without inviting them.',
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

class _NonMemberMentionPrompt extends StatefulWidget {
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
  final Future<void> Function()? invite;
  final ScaffoldMessengerState? messenger;

  @override
  State<_NonMemberMentionPrompt> createState() =>
      _NonMemberMentionPromptState();
}

class _NonMemberMentionPromptState extends State<_NonMemberMentionPrompt> {
  var _inviting = false;

  void _close([_NonMemberMentionChoice? choice]) =>
      Navigator.of(context).pop(choice);

  Future<void> _invite() async {
    final invite = widget.invite;
    if (invite == null) return _close(_NonMemberMentionChoice.invite);
    if (_inviting) return;
    setState(() => _inviting = true);
    String? failure;
    try {
      await invite().timeout(_inviteTimeout);
    } on ActiveCommunityChangedError {
      _reportSendCancelledByCommunitySwitch(widget.messenger);
      failure = '';
    } on TimeoutException {
      failure = 'Not sent. The invite didn’t finish in time. Try again.';
    } catch (error) {
      failure = _sendFailureMessage(error);
    }
    if (!mounted) return;
    // Nothing else closes the prompt while the invite runs.
    _inviting = false;
    if (failure == null) return _close(_NonMemberMentionChoice.invite);
    if (failure.isNotEmpty) {
      widget.messenger?.showFeedbackSnackBar(
        SnackBar(content: Text(failure)),
        kind: ToastKind.error,
      );
    }
    _close();
  }

  @override
  Widget build(BuildContext context) => PopScope(
    // Back, the barrier and the back gesture can't close it mid-invite: the
    // add may already have landed, and the draft it was sent for must stay.
    canPop: !_inviting,
    child: AlertDialog(
      title: Text(widget.title),
      content: Text(widget.message),
      actions: [
        TextButton(
          onPressed: _inviting
              ? null
              : () => _close(_NonMemberMentionChoice.sendWithoutInviting),
          child: Text(widget.canInvite ? 'Do nothing' : 'Send anyway'),
        ),
        if (widget.canInvite)
          TextButton(
            onPressed: _inviting ? null : () => unawaited(_invite()),
            child: Text(_inviting ? 'Inviting…' : 'Invite'),
          ),
      ],
    ),
  );
}
