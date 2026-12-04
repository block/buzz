part of '../compose_bar.dart';

class _ComposerAccessibilityObserver extends WidgetsBindingObserver {
  _ComposerAccessibilityObserver(this.onChange);
  final VoidCallback onChange;
  @override
  void didChangeAccessibilityFeatures() => onChange();
}

bool _useComposerReducedMotion(BuildContext context) {
  final dispatcher = View.of(context).platformDispatcher;
  final reduceMotion = useState(dispatcher.accessibilityFeatures.reduceMotion);
  useEffect(() {
    final observer = _ComposerAccessibilityObserver(() {
      reduceMotion.value = dispatcher.accessibilityFeatures.reduceMotion;
    });
    WidgetsBinding.instance.addObserver(observer);
    return () => WidgetsBinding.instance.removeObserver(observer);
  }, [dispatcher]);
  return MediaQuery.disableAnimationsOf(context) || reduceMotion.value;
}

String _composerDraftIdentity(WidgetRef ref) =>
    '${ref.watch(relayConfigProvider).baseUrl}'
    ':${ref.watch(myPubkeyProvider) ?? 'anon'}';

void _useComposerFocusRestorer({
  required ValueChanged<VoidCallback>? onChanged,
  required ValueNotifier<bool> isExpanded,
  required FocusNode focusNode,
  required VoidCallback expand,
}) {
  useEffect(() {
    if (onChanged == null) return null;

    var isCurrent = true;
    void restoreFocus() {
      if (!isCurrent) return;
      if (isExpanded.value) {
        focusNode.requestFocus();
      } else {
        expand();
      }
    }

    onChanged(restoreFocus);
    return () => isCurrent = false;
  }, [onChanged, focusNode]);
  // Mod+L on a hardware keyboard focuses the composer the same way.
  final latestExpand = useRef(expand)..value = expand;
  final context = useContext();
  useEffect(
    () => registerShortcutComposer(context, () {
      isExpanded.value ? focusNode.requestFocus() : latestExpand.value();
    }),
    [focusNode],
  );
}

void _useComposerChannelNames(
  _MarkdownEditingController controller,
  AsyncValue<List<Channel>> channelsAsync,
) {
  // The composer rebuilds on every keystroke and keyboard frame, so build the
  // name map and its key only when the channel list itself changes.
  final channels = channelsAsync.asData?.value;
  final (:channelNames, :channelNamesKey) = useMemoized(() {
    final names = {
      for (final channel in channels ?? const <Channel>[])
        channel.name.toLowerCase(): channel.id,
    };
    final key = names.entries
        .map((entry) => '${entry.key}\u0000${entry.value}')
        .join('\u0001');
    return (channelNames: names, channelNamesKey: key);
  }, [channels]);
  useEffect(() {
    controller.setChannelNames(channelNames);
    return null;
  }, [controller, channelNamesKey]);
}

// Springs the composer between its capsule and expanded shapes. On Android
// the expansion waits for the IME transition to start.
void _useComposerExpansionMotion({
  required AnimationController controller,
  required ValueNotifier<bool> isExpanded,
  required ValueNotifier<bool> androidImeTransitionStarted,
  required bool reducedMotion,
}) {
  useEffect(() {
    final target = isExpanded.value && androidImeTransitionStarted.value
        ? 1.0
        : 0.0;
    if (reducedMotion) {
      controller.value = target;
    } else if ((controller.value - target).abs() > 0.001) {
      controller.animateWith(
        SpringSimulation(
          SpringDescription.withDurationAndBounce(
            duration: const Duration(milliseconds: 220),
            bounce: 0.08,
          ),
          controller.value,
          target,
          0,
          snapToEnd: true,
        ),
      );
    }
    return null;
  }, [isExpanded.value, androidImeTransitionStarted.value, reducedMotion]);
}

// iOS only: whether the clipboard holds an image, for the paste action.
// Re-checked when the field takes focus and when the app resumes.
void _useComposerClipboardImage({
  required BuildContext context,
  required WidgetRef ref,
  required FocusNode focusNode,
  required ValueNotifier<bool> clipboardHasImage,
}) {
  useEffect(() {
    if (defaultTargetPlatform != TargetPlatform.iOS) return null;

    var disposed = false;
    Future<void> refreshClipboardAvailability() async {
      final hasImage = await ref
          .read(mediaUploadServiceProvider)
          .clipboardHasImage();
      if (!disposed && context.mounted) {
        clipboardHasImage.value = hasImage;
      }
    }

    void refreshWhenFocused() {
      if (focusNode.hasFocus) refreshClipboardAvailability();
    }

    final lifecycleListener = AppLifecycleListener(
      onResume: refreshClipboardAvailability,
    );
    focusNode.addListener(refreshWhenFocused);
    refreshClipboardAvailability();
    return () {
      disposed = true;
      focusNode.removeListener(refreshWhenFocused);
      lifecycleListener.dispose();
    };
  }, [focusNode]);
}

const _typingThrottleMs = 3000;

/// How long a keyboard that was up before an inactive spell may take to come
/// back after the app resumes. iOS restores it natively a few hundred
/// milliseconds after `resumed` (flutter/flutter#189051 logs about 0.4 s).
const _composerKeyboardRestoreGrace = Duration(seconds: 1);

// Keyboard show/hide drives Android IME lift and collapses on hide.
void _useComposerKeyboardMetrics({
  required BuildContext context,
  required FocusNode focusNode,
  required _ComposerVoiceNote voiceNote,
  required ObjectRef<Timer?> androidImeFallbackTimer,
  required ValueNotifier<bool> androidImeTransitionStarted,
  required VoidCallback collapseComposer,
  required ValueNotifier<_AttachmentSurface> attachmentSurface,
  required ValueNotifier<bool> expanded,
  bool Function()? keepKeyboardSpace,
}) {
  final dismissedBehindMenu = useRef(false);
  useEffect(() {
    void finishDismissal() {
      if (!dismissedBehindMenu.value ||
          attachmentSurface.value != _AttachmentSurface.closed) {
        return;
      }
      dismissedBehindMenu.value = false;
      if (View.of(context).viewInsets.bottom != 0) return;
      expanded.value = false;
      focusNode.unfocus();
    }

    attachmentSurface.addListener(finishDismissal);
    return () => attachmentSurface.removeListener(finishDismissal);
  }, [attachmentSurface, focusNode]);
  final appView = View.of(context);
  useEffect(() {
    final observer = _ComposerKeyboardMetricsObserver(
      view: appView,
      onKeyboardShown: () {
        androidImeFallbackTimer.value?.cancel();
        androidImeTransitionStarted.value = true;
      },
      onKeyboardHidden: () {
        androidImeFallbackTimer.value?.cancel();
        if (defaultTargetPlatform == TargetPlatform.android) {
          androidImeTransitionStarted.value = false;
        }
        dismissedBehindMenu.value =
            defaultTargetPlatform == TargetPlatform.android &&
            attachmentSurface.value == _AttachmentSurface.menu;
        if (keepKeyboardSpace?.call() ?? false) return;
        voiceNote.onKeyboardHidden();
        collapseComposer();
        focusNode.unfocus();
      },
    );
    WidgetsBinding.instance.addObserver(observer);
    return () {
      WidgetsBinding.instance.removeObserver(observer);
      observer.dispose();
    };
  }, [appView, focusNode, voiceNote.isPreparing]);
}

class _ComposerKeyboardMetricsObserver with WidgetsBindingObserver {
  final FlutterView view;
  final VoidCallback onKeyboardShown;
  final VoidCallback onKeyboardHidden;
  final ValueChanged<double>? onKeyboardInsetChanged;
  bool _wasVisible;
  Timer? _restoreGrace;

  _ComposerKeyboardMetricsObserver({
    required this.view,
    required this.onKeyboardShown,
    required this.onKeyboardHidden,
    this.onKeyboardInsetChanged,
  }) : _wasVisible = view.viewInsets.bottom > 0;

  // iOS drops the keyboard inset while the app is inactive (Control Center,
  // the app switcher) and restores the keyboard natively after it resumes.
  // Treating that drop as a dismissal collapsed the composer and left the
  // restored keyboard attached to no field. So ignore metrics until the app
  // resumes, and give a keyboard that was up the restore grace to return
  // before deciding it was dismissed.
  @override
  void didChangeMetrics() {
    final lifecycle = WidgetsBinding.instance.lifecycleState;
    if (lifecycle != null && lifecycle != AppLifecycleState.resumed) return;
    if (_restoreGrace != null) {
      if (view.viewInsets.bottom <= 0) return;
      _cancelRestoreGrace();
    }
    _reconcile();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state != AppLifecycleState.resumed) {
      _cancelRestoreGrace();
      return;
    }
    if (_wasVisible && view.viewInsets.bottom <= 0) {
      _restoreGrace ??= Timer(_composerKeyboardRestoreGrace, () {
        _restoreGrace = null;
        _reconcile();
      });
      return;
    }
    _reconcile();
  }

  void dispose() => _cancelRestoreGrace();

  void _cancelRestoreGrace() {
    _restoreGrace?.cancel();
    _restoreGrace = null;
  }

  void _reconcile() {
    onKeyboardInsetChanged?.call(view.viewInsets.bottom);
    final isVisible = view.viewInsets.bottom > 0;
    if (!_wasVisible && isVisible) onKeyboardShown();
    if (_wasVisible && !isVisible) onKeyboardHidden();
    _wasVisible = isVisible;
  }
}

void _runComposerAction(VoidCallback action) {
  unawaited(HapticFeedback.selectionClick());
  action();
}

void _showComposerEmojiPicker(
  BuildContext context,
  ValueChanged<String> onSelect,
  bool Function(ComposerGif) onGifSelected,
  VoidCallback onDismiss,
) {
  showEmojiPicker(
    onGifSelected: onGifSelected,
    context: context,
    onSelect: (emoji) => _runComposerAction(() => onSelect(emoji)),
    onDismiss: onDismiss,
  );
}

void _dismissComposerKeyboard(FocusNode focusNode) {
  focusNode.unfocus();
  unawaited(SystemChannels.textInput.invokeMethod<void>('TextInput.hide'));
}

void _chooseComposerAttachment(
  BuildContext context,
  ValueNotifier<_AttachmentSurface> attachmentSurface,
  ValueNotifier<String?> uploadError,
  Future<void> Function() choose, {
  ValueNotifier<_InputTool?>? inputTool,
  String? errorMessage,
}) {
  if (defaultTargetPlatform == TargetPlatform.android) inputTool?.value = null;
  attachmentSurface.value = _AttachmentSurface.closed;
  unawaited(() async {
    try {
      await choose();
    } catch (error) {
      if (context.mounted) {
        uploadError.value = errorMessage ?? _formatUploadError(error);
      }
    } finally {
      if (context.mounted &&
          inputTool?.value == _InputTool.attachments &&
          attachmentSurface.value == _AttachmentSurface.closed) {
        attachmentSurface.value = _AttachmentSurface.menu;
      }
    }
  }());
}

Duration _composerMotionDuration(
  bool reducedMotion,
  _AttachmentSurface surface,
) => reducedMotion
    ? Duration.zero
    : Duration(
        milliseconds:
            surface == _AttachmentSurface.camera ||
                surface == _AttachmentSurface.photos
            ? 320
            : 250,
      );

void _expandComposer({
  required BuildContext context,
  required ValueNotifier<bool> isExpanded,
  required ValueNotifier<_AttachmentSurface> attachmentSurface,
  required VoidCallback? onFocusRequested,
  required FocusNode focusNode,
  required FlutterView view,
  required ValueNotifier<bool> androidImeTransitionStarted,
  required ObjectRef<Timer?> androidImeFallbackTimer,
}) {
  if (isExpanded.value) return;
  attachmentSurface.value = _AttachmentSurface.closed;
  onFocusRequested?.call();
  isExpanded.value = true;
  // Attach the editor before requesting focus so native restoration cannot
  // reopen a composer behind a popped route.
  WidgetsBinding.instance.addPostFrameCallback((_) {
    if (context.mounted && isExpanded.value) focusNode.requestFocus();
  });
  if (defaultTargetPlatform != TargetPlatform.android) return;
  androidImeFallbackTimer.value?.cancel();
  if (view.viewInsets.bottom > 0) {
    androidImeTransitionStarted.value = true;
    return;
  }
  androidImeTransitionStarted.value = false;
  androidImeFallbackTimer.value = Timer(const Duration(milliseconds: 250), () {
    if (context.mounted && isExpanded.value) {
      androidImeTransitionStarted.value = true;
    }
  });
}

/// The chooser above an editor's field. Its rows and Retry sit in the
/// field's [TextFieldTapRegion]: a mouse or stylus press outside that region
/// unfocuses the field, and the chooser follows focus, so a press on a row
/// would remove the row before its release could pick it.
Widget _composerSuggestionPanel({
  required List<Channel> channelSuggestions,
  required List<MentionCandidate> mentionSuggestions,
  required Set<String> unavailableMentions,
  required bool mentionSearchFailed,
  required bool reserveMentionHeight,
  required bool mentionSearching,
  required VoidCallback onMentionSearchRetry,
  required Map<String, UserProfile> userCache,
  required String? currentPubkey,
  required ValueChanged<Channel> onChannelSelect,
  required ValueChanged<MentionCandidate> onMentionSelect,
}) => channelSuggestions.isNotEmpty
    ? KeyedSubtree(
        key: const ValueKey('channel-suggestions'),
        child: TextFieldTapRegion(
          child: _ComposerSearchSuggestions<Channel>(
            surfaceKey: const ValueKey('channel-suggestions-popover'),
            leading: (context, _) => Icon(
              BuzzIcons.hash,
              size: 20,
              color: context.colors.onSurfaceVariant,
            ),
            label: (channel) => channel.name,
            suggestions: channelSuggestions,
            onSelect: onChannelSelect,
          ),
        ),
      )
    : mentionSuggestions.isNotEmpty || mentionSearchFailed
    ? KeyedSubtree(
        key: const ValueKey('mention-suggestions'),
        child: TextFieldTapRegion(
          child: _MentionSuggestions(
            suggestions: mentionSuggestions,
            unavailable: unavailableMentions,
            searchFailed: mentionSearchFailed,
            reserveHeight: reserveMentionHeight,
            searching: mentionSearching,
            onRetry: onMentionSearchRetry,
            userCache: userCache,
            currentPubkey: currentPubkey,
            onSelect: onMentionSelect,
          ),
        ),
      )
    : const SizedBox.shrink(key: ValueKey('no-suggestions'));

_AttachmentSurfacePanel _composerAttachmentPanel({
  required _AttachmentSurface surface,
  required Widget suggestionPanel,
  required VoidCallback onBack,
  required VoidCallback onCamera,
  required VoidCallback onPhotos,
  required VoidCallback onVideo,
  required VoidCallback onVoiceNote,
  required VoidCallback onFiles,
  required Future<void> Function(XFile image) onCapture,
  required Future<List<XFile>> Function() onPickAllPhotos,
  required Future<void> Function(List<XFile> photos) onChoosePhotos,
  required Future<void> Function(List<XFile> photos) onChooseAllPhotos,
  required Future<void> Function(Future<void> Function()) preparePhotos,
}) => _AttachmentSurfacePanel(
  key: ValueKey(
    surface == _AttachmentSurface.closed
        ? 'composer-suggestions'
        : 'attachment-surface',
  ),
  surface: surface,
  suggestionPanel: suggestionPanel,
  onBack: onBack,
  onCamera: onCamera,
  onPhotos: onPhotos,
  onVideo: onVideo,
  onVoiceNote: onVoiceNote,
  onFiles: onFiles,
  onCapture: onCapture,
  onPickAllPhotos: onPickAllPhotos,
  onChoosePhotos: onChoosePhotos,
  onChooseAllPhotos: onChooseAllPhotos,
  preparePhotos: preparePhotos,
);

const _pastedImageMimeTypes = <String>[
  'image/jpeg',
  'image/jpg',
  'image/png',
  'image/webp',
];

/// Walk backward from [cursor] looking for [trigger] (e.g. `@` or `#`) at a
/// word boundary. Returns the index of the trigger character, or `null` if none
/// is found.
///
/// When [stopAtSpace] is `true` the walk stops at both spaces and newlines —
/// appropriate for `#channel` names which are kebab-case slugs without spaces.
/// When `false`, only newlines stop the walk, allowing multi-word queries like
/// `@Alice Smith` to match members with multi-word display names.
@visibleForTesting
int? findTrigger(
  String text,
  int cursor,
  String trigger, {
  bool stopAtSpace = true,
}) {
  for (var i = cursor - 1; i >= 0; i--) {
    final ch = text[i];
    if (ch == '\n') break;
    if (stopAtSpace && ch == ' ') break;
    if (ch == trigger) {
      if (i == 0 || text[i - 1] == ' ' || text[i - 1] == '\n') {
        return i;
      }
      break;
    }
  }
  return null;
}

/// Replace the range `[start, cursor)` with [replacement] and move the cursor
/// to the end of the replacement. Used by both mention and channel insertion.
@visibleForTesting
void spliceAndMoveCursor(
  TextEditingController controller,
  FocusNode focusNode, {
  required int start,
  required String replacement,
}) {
  final text = controller.text;
  final cursor =
      (controller.selection.isValid
              ? controller.selection.baseOffset
              : text.length)
          .clamp(start, text.length);

  _replaceComposerRange(
    controller,
    start: start,
    end: cursor,
    replacement: replacement,
    caret: start + replacement.length,
  );
  focusNode.requestFocus();
}

/// Replaces `[start, end)` of [controller]'s text for a composer command.
/// The composer's own controller moves its bound mentions by the exact
/// range, see [_MarkdownEditingController.replaceRange]; [keptShift] says
/// the replaced text is kept inside [replacement], that far in.
void _replaceComposerRange(
  TextEditingController controller, {
  required int start,
  required int end,
  required String replacement,
  required int caret,
  int? keptShift,
}) {
  if (controller is _MarkdownEditingController) {
    controller.replaceRange(
      start: start,
      end: end,
      replacement: replacement,
      caret: caret,
      keptShift: keptShift,
    );
    return;
  }
  controller.value = TextEditingValue(
    text: controller.text.replaceRange(start, end, replacement),
    selection: TextSelection.collapsed(offset: caret),
  );
}

/// Channel members as the send resolves typed names: loaded members, or the
/// cached roster while they load.
List<MentionCandidate> _typedMemberCandidates({
  required AsyncValue<List<ChannelMember>> membersAsync,
  required SessionStatus sessionStatus,
  required List<ChannelMember> cachedMembers,
  required Map<String, UserProfile> userCache,
  required Map<String, String>? agentOwners,
}) => buildMentionCandidates(
  members: channelMembersForAutocomplete(
    membersAsync: membersAsync,
    sessionStatus: sessionStatus,
    cachedMembers: cachedMembers,
  ),
  relayAgents: const [],
  sharedChannelIds: const {},
  userCache: userCache,
  ownerByAgentPubkey: agentOwners ?? const {},
);

/// Insert [trigger] (e.g. `@` or `#`) at the cursor position, prefixed with
/// a space if needed for word separation. Used by `triggerMention` and
/// `triggerChannel`.
void _insertTriggerAtCursor(
  TextEditingController controller,
  FocusNode focusNode,
  String trigger,
) {
  final text = controller.text;
  final cursor = controller.selection.isValid
      ? controller.selection.baseOffset
      : text.length;
  final needsSpace =
      cursor > 0 && text[cursor - 1] != ' ' && text[cursor - 1] != '\n';
  final insert = needsSpace ? ' $trigger' : trigger;
  // Inserted at the caret, never over a selection: a selected chip stays.
  _replaceComposerRange(
    controller,
    start: cursor,
    end: cursor,
    replacement: insert,
    caret: cursor + insert.length,
  );
  focusNode.requestFocus();
}

/// Outcome of the non-member mention prompt. `null` (dialog dismissed)
/// cancels the send and keeps the draft.
enum _NonMemberMentionChoice { invite, sendWithoutInviting }

/// User-facing text for a failed add or send.
String _composeSendErrorMessage(Object error) {
  if (error is AddMembersException) return error.message;
  return relayErrorText(error);
}

/// Describes why a text send failed. A community switch is reported
/// separately by [_reportSendCancelledByCommunitySwitch]. Failures after the
/// EVENT went out say "Not confirmed": the relay may have accepted it.
String _sendFailureMessage(Object error) => switch (error) {
  RelayNotConnectedError() => 'Not sent. No connection.',
  RelayAckTimeoutError() => "Not confirmed. The relay didn't respond.",
  RelayAckLostError() => 'Not confirmed. Connection lost.',
  TimeoutException() => "Not sent. The relay didn't respond.",
  StateError(:final message) => 'Not sent: $message',
  _DmAddRefused(:final message) => 'Not sent. $message',
  _ => 'Not sent: ${_composeSendErrorMessage(error)}',
};

/// Send a typing indicator over the WebSocket (fire-and-forget).
///
/// Desktop sends these as `["EVENT", signedEvent]` over the WebSocket — not
/// via HTTP. Ephemeral events like typing indicators are broadcast-only and
/// the relay doesn't persist them, so the HTTP `/api/events` endpoint may
/// silently discard them.
void _sendTypingIndicator(
  WidgetRef ref, {
  required String channelId,
  String? threadHeadId,
  String? rootId,
}) {
  try {
    final config = ref.read(relayConfigProvider);
    final nsec = config.nsec;
    if (nsec == null || nsec.isEmpty) return;

    final privkeyHex = nostr.Nip19.decode(payload: nsec).data;
    if (privkeyHex.isEmpty) return;

    final tags = <List<String>>[
      ['h', channelId],
      if (threadHeadId != null && rootId != null && rootId != threadHeadId) ...[
        ['e', rootId, '', 'root'],
        ['e', threadHeadId, '', 'reply'],
      ] else if (threadHeadId != null)
        ['e', threadHeadId, '', 'reply'],
    ];

    final event = signNostrEvent(
      kind: EventKind.typingIndicator,
      content: '',
      tags: tags,
      secretKey: privkeyHex,
    );

    // Send directly over WebSocket — fire-and-forget, matching desktop.
    final session = ref.read(relaySessionProvider.notifier);
    session.sendRaw(['EVENT', event.toMap()]);
  } catch (_) {
    // Fire-and-forget — typing indicator failure is non-fatal.
  }
}

/// Reports a send that was cancelled because the active community changed.
///
/// The send path is fire-and-forget, so a `StateError` escaping it would be
/// silent. The composer's own error line cannot carry this message either: the
/// identity change that causes the failure also resets that state on the next
/// frame, so [messenger] must be resolved before the send's first `await`.
void _reportSendCancelledByCommunitySwitch(ScaffoldMessengerState? messenger) {
  messenger?.showFeedbackSnackBar(
    const SnackBar(content: Text('Not sent. Community changed.')),
    kind: ToastKind.error,
  );
}

/// What an add attempt left undone: who is still a non-member, and why.
@immutable
class _NonMemberAddOutcome {
  final List<String> notAdded;
  final List<String> errors;

  const _NonMemberAddOutcome({required this.notAdded, required this.errors});

  static const empty = _NonMemberAddOutcome(notAdded: [], errors: []);
}

/// Adds mentioned non-members to the channel before a send.
///
/// Agents are added silently with the `bot` role; humans are only passed here
/// after they have been explicitly invited from the mention prompt.
///
/// A rejection is reported, never thrown: the send is fire-and-forget, so an
/// escaping error would drop the message with nothing shown. [StateError] still
/// propagates — a community switch must cancel the whole send.
Future<_NonMemberAddOutcome> _addMentionedNonMembers(
  ChannelActions channelActions, {
  required String channelId,
  required List<String> agentPubkeys,
  required List<String> humanPubkeys,
  required bool canAddMembers,
}) async {
  final pending = [
    if (agentPubkeys.isNotEmpty) (agentPubkeys, 'bot'),
    if (humanPubkeys.isNotEmpty) (humanPubkeys, 'member'),
  ];
  if (pending.isEmpty) return _NonMemberAddOutcome.empty;

  // A non-member cannot add anyone to a private channel: skip the doomed
  // kind:9000 rather than trading it for a relay rejection.
  if (!canAddMembers) {
    return _NonMemberAddOutcome(
      notAdded: [for (final (pubkeys, _) in pending) ...pubkeys],
      errors: const [privateChannelAddDeniedMessage],
    );
  }

  final notAdded = <String>[];
  final errors = <String>[];
  for (final (pubkeys, role) in pending) {
    try {
      await channelActions.addMembers(
        channelId: channelId,
        pubkeys: pubkeys,
        role: role,
      );
    } on StateError {
      rethrow;
    } catch (error) {
      notAdded.addAll(
        error is AddMembersException ? error.failures.keys : pubkeys,
      );
      errors.add(_composeSendErrorMessage(error));
    }
  }
  return _NonMemberAddOutcome(notAdded: notAdded, errors: errors);
}

/// Why a send stopped before posting: its mentioned agents could not join
/// the DM. The draft stays, so a tagged agent is never silently unheard.
class _DmAddRefused implements Exception {
  const _DmAddRefused(this.message);

  final String message;

  @override
  String toString() => message;
}

/// Adds mentioned agents to the DM before a send, in place: the relay adds
/// them to this DM or refuses the whole add and changes nothing. Unlike a
/// channel's, a refusal stops the send with [_DmAddRefused], keeping the draft
/// as desktop does. [StateError] still propagates as itself.
Future<void> _addMentionedAgentsToDm(
  ChannelActions channelActions, {
  required String channelId,
  required List<String> agentPubkeys,
  Future<bool> Function()? mayPublish,
}) async {
  if (agentPubkeys.isEmpty) return;
  try {
    await channelActions.addAgentsToDm(
      channelId: channelId,
      pubkeys: agentPubkeys,
      mayPublish: mayPublish,
    );
  } on StateError {
    rethrow;
  } on RelayAckTimeoutError {
    throw const _DmAddRefused('The invite is unconfirmed.');
  } on RelayAckLostError {
    throw const _DmAddRefused('The invite is unconfirmed.');
  } catch (error) {
    throw _DmAddRefused(relayErrorText(error));
  }
}

/// Reports that the draft changed after it was sent, so nothing was sent.
void _reportDraftChanged(
  ScaffoldMessengerState? messenger,
  _OutgoingMentions outgoing,
) => messenger?.showFeedbackSnackBar(
  SnackBar(content: Text(outgoing.afterJoin('Not sent. Message changed.'))),
  kind: ToastKind.error,
);

/// Mentioned identities that aren't in the channel yet, plus whether the sender
/// is allowed to add them at all.
@immutable
class _NonMemberMentionScan {
  final String channelId;

  /// Mentioned people and agents outside the channel, in draft order.
  final List<MentionCandidate> outside;
  final bool canAddMembers;

  /// Whether the destination is a DM. Only agents join a DM from a mention,
  /// so its outside people are sent as references without a prompt.
  final bool isDm;

  /// Whether this is a Solo draft with no channel yet. Nobody joins it from a
  /// mention, so everyone outside is sent as a reference without a prompt.
  final bool isDraft;

  const _NonMemberMentionScan({
    required this.channelId,
    required this.outside,
    required this.canAddMembers,
    required this.isDm,
  }) : isDraft = false;

  /// A Solo draft's scan: [selectedMentions] outside [members].
  _NonMemberMentionScan.draft(
    this.channelId,
    List<MentionCandidate> selectedMentions,
    List<ChannelMember> members,
  ) : outside = [
        for (final candidate in selectedMentions)
          if (!members.any((member) => member.pubkey == candidate.pubkey))
            candidate,
      ],
      canAddMembers = false,
      isDm = true,
      isDraft = true;

  /// Who the mention prompt asks about: everyone outside a channel, the
  /// agents outside a DM, or nobody outside a draft.
  List<MentionCandidate> get asked =>
      isDraft ? const [] : _asked(outside, isDm: isDm);
}

List<MentionCandidate> _asked(
  List<MentionCandidate> outside, {
  required bool isDm,
}) => isDm
    ? [
        for (final candidate in outside)
          if (candidate.isAgent) candidate,
      ]
    : outside;

/// Resolves which mentioned identities are non-members, and whether this
/// identity may add them (see [Channel.canAddMembers]). Any member may add
/// agents to a DM, except an archived one or the relay's moderation DM.
Future<_NonMemberMentionScan> _scanNonMemberMentions(
  WidgetRef ref, {
  required String channelId,
  required List<MentionCandidate> selectedMentions,
  required String? currentPubkey,
  List<ChannelMember>? draftMembers,
  bool queuesOffline = false,
}) async {
  if (draftMembers != null) {
    return _NonMemberMentionScan.draft(
      channelId,
      selectedMentions,
      draftMembers,
    );
  }

  final none = _NonMemberMentionScan(
    channelId: channelId,
    outside: const [],
    canAddMembers: true,
    isDm: false,
  );
  if (selectedMentions.isEmpty) return none;

  // A DM opened ahead of a reloading list is found without waiting for it.
  final channel =
      ref.read(channelsProvider.notifier).channelById(channelId) ??
      (await ref.read(
        channelsProvider.future,
      )).firstWhere((candidate) => candidate.id == channelId);

  // A DM decides who is inside it the way its send does: by current
  // membership, or by the channel metadata when membership is unavailable.
  // A channel needs its membership; a failure here reaches the send, which
  // reports it and keeps the draft.
  List<ChannelMember> members;
  if (channel.isDm) {
    try {
      members = await ref.read(channelMembersProvider(channelId).future);
    } catch (_) {
      members = const [];
    }
  } else {
    members = await ref.read(channelMembersProvider(channelId).future);
    // Offline without a saved roster, nobody is known to be outside. The
    // queued send checks membership when it is delivered.
    if (queuesOffline &&
        members.isEmpty &&
        ref.read(relaySessionProvider).status != SessionStatus.connected) {
      return none;
    }
  }
  final memberPubkeys = {
    if (channel.isDm)
      for (final pubkey in dmParticipantPubkeys(channel, members))
        pubkey.toLowerCase()
    else
      for (final member in members) member.pubkey.toLowerCase(),
  };
  String? selfRole;
  if (currentPubkey != null) {
    final self = currentPubkey.toLowerCase();
    for (final member in members) {
      if (member.pubkey.toLowerCase() == self) {
        selfRole = member.role;
        break;
      }
    }
  }

  final outside = <MentionCandidate>[];
  final seen = <String>{};
  for (final candidate in selectedMentions) {
    final pubkey = candidate.pubkey.toLowerCase();
    if (memberPubkeys.contains(pubkey) || !seen.add(pubkey)) continue;
    outside.add(candidate);
  }

  return _NonMemberMentionScan(
    channelId: channelId,
    outside: outside,
    // Checked only when someone would be asked, so other sends never wait.
    canAddMembers: !channel.isDm
        ? channel.canAddMembers(selfRole)
        : _asked(outside, isDm: true).isNotEmpty &&
              selfRole != null &&
              !channel.isArchived &&
              await _dmAddsAgentsInPlace(ref, memberPubkeys),
    isDm: channel.isDm,
  );
}

/// Starts reading the relay's information once [candidate], an agent
/// outside the DM [channel], is picked, so the send usually finds it loaded:
/// see [relayInformationProvider] and [_dmAddsAgentsInPlace].
void _loadDmRelayInformation(
  WidgetRef ref,
  Channel? channel,
  MentionCandidate candidate,
  AsyncValue<List<ChannelMember>> members,
) {
  if (channel?.isDm != true || !candidate.isAgent) return;
  final pubkey = candidate.pubkey.toLowerCase();
  final known = members.asData?.value ?? const <ChannelMember>[];
  if (known.any((member) => member.pubkey.toLowerCase() == pubkey)) return;
  final relayUrl = ref.read(relayConfigProvider).baseUrl;
  ref.read(relayInformationProvider(relayUrl).future).ignore();
}

/// How long a send that would ask about an outside agent waits for relay
/// information it hasn't loaded yet, as after a restored draft or a reconnect.
const _dmRelayInformationWait = Duration(seconds: 5);

/// Whether this community's relay adds agents to a DM of [memberPubkeys] in
/// place. Waits for relay information still loading, up to
/// [_dmRelayInformationWait]; none in time, or a failed read, means no.
/// The relay's moderation DM only carries its notices, so nobody joins it.
Future<bool> _dmAddsAgentsInPlace(
  WidgetRef ref,
  Set<String> memberPubkeys,
) async {
  final relayUrl = ref.read(relayConfigProvider).baseUrl;
  RelayInformation? info;
  try {
    info = await ref
        .read(relayInformationProvider(relayUrl).future)
        .timeout(_dmRelayInformationWait);
  } catch (_) {
    info = null;
  }
  final author = info?.author;
  return info != null &&
      info.addsAgentsToDm &&
      (author == null || !memberPubkeys.contains(author.toLowerCase()));
}

/// The p-tags and `mention` reference tags an outgoing message should carry.
///
/// Anyone who ends up *not* added is demoted from a p-tag to a reference tag so
/// their name still renders without notifying a non-member — mirrors desktop's
/// `mergeOutgoingTagsWithReferenceMentions`.
class _OutgoingMentions {
  List<String> pubkeys;
  final List<List<String>> referenceTags = [];
  List<MentionCandidate> _invited = const [];

  /// Agents the relay confirmed joined this DM before the send.
  List<String> joined = const [];

  /// Sends [payload] to these recipients and references through [onSend],
  /// counting the agents just added as members of this send's DM.
  Future<void> send(ComposeBarOnSend onSend, _ComposeDraftPayload payload) =>
      withConfirmedDmMembers(
        joined,
        () => onSend(
          payload.content,
          pubkeys,
          mediaTags: [...payload.mediaTags, ...referenceTags],
        ),
      );

  /// [failure], saying first that the invite went through when it did.
  String afterJoin(String failure) =>
      joined.isEmpty ? failure : 'Added to the DM. $failure';

  _OutgoingMentions(List<MentionCandidate> selectedMentions)
    : pubkeys = LinkedHashSet<String>.from(
        selectedMentions.map((candidate) => candidate.pubkey.toLowerCase()),
      ).toList();

  void demote(Iterable<String> demoted) {
    final excluded = {for (final pubkey in demoted) pubkey.toLowerCase()};
    if (excluded.isEmpty) return;
    pubkeys = [
      for (final pubkey in pubkeys)
        if (!excluded.contains(pubkey)) pubkey,
    ];
    referenceTags.addAll([
      for (final pubkey in excluded) ['mention', pubkey],
    ]);
  }

  /// Applies the mention prompt's outcome: invite everyone outside, or send
  /// with them as references. In a channel agents and people are treated the
  /// same; in a DM only agents are asked about.
  void resolveOutsideChoice(
    _NonMemberMentionChoice choice,
    List<MentionCandidate> outside,
  ) {
    switch (choice) {
      case _NonMemberMentionChoice.invite:
        _invited = outside;
      case _NonMemberMentionChoice.sendWithoutInviting:
        demote([for (final candidate in outside) candidate.pubkey]);
    }
  }

  /// Adds the agents the DM [scan] asked about to it in place, from the
  /// mention prompt while it stays open. A refusal throws. [mayPublish] stops
  /// an add the prompt no longer waits for.
  Future<void> inviteToDm(
    ChannelActions channelActions,
    _NonMemberMentionScan scan,
    Future<bool> Function() mayPublish,
  ) async {
    final pubkeys = [
      for (final agent in scan.asked) agent.pubkey.toLowerCase(),
    ];
    await _addMentionedAgentsToDm(
      channelActions,
      channelId: scan.channelId,
      agentPubkeys: pubkeys,
      mayPublish: mayPublish,
    );
    joined = pubkeys;
  }

  /// Adds the scanned non-members of a channel; whatever didn't land is
  /// demoted and reported. A DM's agents were added by [inviteToDm].
  Future<void> addNonMembers(
    ChannelActions channelActions,
    _NonMemberMentionScan scan,
    ScaffoldMessengerState? messenger,
  ) async {
    if (scan.isDm) return;
    final outcome = await _addMentionedNonMembers(
      channelActions,
      channelId: scan.channelId,
      agentPubkeys: [
        for (final candidate in _invited)
          if (candidate.isAgent) candidate.pubkey.toLowerCase(),
      ],
      humanPubkeys: [
        for (final candidate in _invited)
          if (!candidate.isAgent) candidate.pubkey.toLowerCase(),
      ],
      canAddMembers: scan.canAddMembers,
    );
    demote(outcome.notAdded);
    if (outcome.errors.isNotEmpty) {
      messenger?.showFeedbackSnackBar(
        SnackBar(content: Text(outcome.errors.join(' '))),
        kind: ToastKind.error,
      );
    }
  }
}

VoidCallback _composerEmojiAction(
  BuildContext context,
  FocusNode focusNode,
  ValueNotifier<_InputTool?> inputTool,
  ValueNotifier<_AttachmentSurface> attachmentSurface,
  ValueNotifier<bool> isEmojiPickerOpen,
  ValueChanged<String> insertEmoji,
  bool Function(ComposerGif) onGifSelected,
) => () {
  if (isEmojiPickerOpen.value) return;
  _dismissComposerKeyboard(focusNode);
  inputTool.value = null;
  attachmentSurface.value = _AttachmentSurface.closed;
  isEmojiPickerOpen.value = true;
  _showComposerEmojiPicker(context, insertEmoji, onGifSelected, () {
    if (!context.mounted) return;
    isEmojiPickerOpen.value = false;
    focusNode.requestFocus();
    // Native sheets can hide the keyboard without removing Flutter focus.
    // Wait for an unfocused draft to reconnect before showing its keyboard.
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!context.mounted || !focusNode.hasFocus) return;
      unawaited(SystemChannels.textInput.invokeMethod<void>('TextInput.show'));
    });
  });
};

OverlayPortalController _useComposerSuggestionPortal(BuildContext context) {
  final controller = useMemoized(OverlayPortalController.new);
  useEffect(() {
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (context.mounted) controller.show();
    });
    return null;
  }, [controller]);
  return controller;
}

/// Insert an emoji without restoring the keyboard underneath a native picker.
void _insertComposerEmoji(
  TextEditingController controller,
  FocusNode focusNode,
  String emoji, {
  required bool restoreFocus,
}) {
  final text = controller.text;
  final selection = controller.selection;
  final cursor = selection.isValid
      ? selection.baseOffset.clamp(0, text.length)
      : text.length;
  _replaceComposerRange(
    controller,
    start: cursor,
    end: cursor,
    replacement: emoji,
    caret: cursor + emoji.length,
  );
  if (restoreFocus) focusNode.requestFocus();
}

/// Replaces the `:query` before the caret with [choice] when [emojiQuery] is
/// still the active query.
void _selectComposerEmoji(
  _MarkdownEditingController controller,
  FocusNode focusNode,
  ValueNotifier<String?> emojiQuery,
  _EmojiChoice choice,
) {
  final query = _emojiQuery(controller.value);
  if (query == null || query != emojiQuery.value) return;
  final caret = controller.selection.end;
  final start = caret - query.length - 1;
  final suffix = _emojiSuffix.matchAsPrefix(controller.text, caret)!;
  _replaceComposerRange(
    controller,
    start: start,
    end: suffix.end,
    replacement: choice.text,
    caret: start + choice.text.length,
  );
  focusNode.requestFocus();
  emojiQuery.value = null;
}
