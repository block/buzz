part of '../compose_bar.dart';

class _ComposeBarLayout extends HookWidget {
  final GlobalKey surfaceKey;
  final VoidCallback? removeEmptyEdit;
  final Widget? voiceNoteRecorder;
  final bool keyboardToolbar;
  final VoidCallback? onTextTap;
  final List<_PendingAttachment> attachments;
  final ValueChanged<int> onRemoveAttachment;
  final String? uploadError;
  final bool isExpanded;
  final _MarkdownEditingController controller;
  final FocusNode focusNode;
  final EditableTextContextMenuBuilder contextMenuBuilder;
  final ValueChanged<KeyboardInsertedContent> onContentInserted;
  final VoidCallback onSend;
  final KeyEventResult Function(FocusNode, KeyEvent) onKeyEvent;
  final String resolvedHint;
  final _AttachmentSurface attachmentSurface;
  final ValueChanged<BuildContext> onAttachmentTap;
  final VoidCallback onExpand;
  final Animation<double> expansionAnimation;
  final bool formattingOpen;
  final VoidCallback onCloseFormatting;
  final Duration motionDuration;
  final Duration resizeDuration;
  final void Function(String prefix, [String? suffix]) onFormat;
  final VoidCallback onMention;
  final VoidCallback onChannel;
  final VoidCallback onEmoji;
  final VoidCallback onVoiceNote;
  final VoidCallback onOpenFormatting;
  final bool canSend;
  final bool hasPendingUploads;
  final bool isSending;
  final bool readOnly;
  final TextStyle textStyle;

  const _ComposeBarLayout({
    required this.surfaceKey,
    this.removeEmptyEdit,
    required this.textStyle,
    required this.voiceNoteRecorder,
    this.keyboardToolbar = false,
    this.onTextTap,
    required this.attachments,
    required this.onRemoveAttachment,
    required this.uploadError,
    required this.isExpanded,
    required this.controller,
    required this.focusNode,
    required this.contextMenuBuilder,
    required this.onContentInserted,
    required this.onSend,
    required this.onKeyEvent,
    required this.resolvedHint,
    required this.attachmentSurface,
    required this.onAttachmentTap,
    required this.onExpand,
    required this.expansionAnimation,
    required this.formattingOpen,
    required this.onCloseFormatting,
    required this.motionDuration,
    required this.resizeDuration,
    required this.onFormat,
    required this.onMention,
    required this.onChannel,
    required this.onEmoji,
    required this.onVoiceNote,
    required this.onOpenFormatting,
    required this.canSend,
    required this.hasPendingUploads,
    required this.isSending,
    this.readOnly = false,
  });

  @override
  Widget build(BuildContext context) {
    final recordingTransition = useAnimationController(
      duration: motionDuration,
      reverseDuration: MediaQuery.disableAnimationsOf(context)
          ? Duration.zero
          : const Duration(milliseconds: 140),
      initialValue: voiceNoteRecorder == null ? 0 : 1,
    );
    useEffect(() {
      if (voiceNoteRecorder == null) {
        recordingTransition.reverse();
      } else {
        recordingTransition.forward();
      }
      return null;
    }, [voiceNoteRecorder != null, motionDuration]);
    return _DragDownToDismissKeyboard(
      child: _buildBar(context, recordingTransition),
    );
  }

  Widget _buildBar(
    BuildContext context,
    Animation<double> recordingTransition,
  ) {
    final hasDraft = controller.text.isNotEmpty;
    final inactiveText = Text(
      hasDraft ? controller.text : resolvedHint,
      maxLines: hasDraft ? null : 1,
      overflow: hasDraft ? TextOverflow.clip : TextOverflow.ellipsis,
      style: textStyle.copyWith(
        color: hasDraft
            ? context.colors.onSurface
            : context.colors.onSurfaceVariant,
      ),
    );
    final hasVoiceNoteAttachment = attachments.any(
      (attachment) => attachment.kind == _PendingAttachmentKind.voiceNote,
    );
    final composerContent = Column(
      key: ValueKey(
        hasVoiceNoteAttachment
            ? 'composer-voice-note-preview-content'
            : 'composer-standard-content',
      ),
      mainAxisSize: MainAxisSize.min,
      children: [
        if (attachments.isNotEmpty) ...[
          _AttachmentStrip(
            attachments: attachments,
            onRemove: onRemoveAttachment,
          ),
          const SizedBox(height: Grid.xxs),
        ],
        if (uploadError case final error?) ...[
          Align(
            alignment: Alignment.centerLeft,
            child: Text(
              error,
              style: messageCaptionTextStyle.copyWith(
                color: context.colors.error,
              ),
            ),
          ),
          const SizedBox(height: Grid.xxs),
        ],
        // Keep the default state out of the focus system entirely so
        // restored native focus cannot expand a newly opened channel.
        if (isExpanded && keyboardToolbar)
          ConstrainedBox(
            constraints: const BoxConstraints(minHeight: 28),
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.center,
              children: [
                Expanded(
                  child: defaultTargetPlatform == TargetPlatform.android
                      ? _withHeightMotion(_buildTextField(context))
                      : _buildTextField(context),
                ),
                _IosEmptyComposerActions(onEmoji: onEmoji, enabled: !readOnly),
              ],
            ),
          )
        else if (isExpanded)
          _withHeightMotion(_buildTextField(context))
        else
          ConstrainedBox(
            constraints: BoxConstraints(minHeight: keyboardToolbar ? 28 : 0),
            child: Row(
              children: [
                if (!keyboardToolbar) ...[
                  _AttachmentTrigger(
                    surface: attachmentSurface,
                    formattingOpen: false,
                    onTap: onAttachmentTap,
                  ),
                  const SizedBox(width: Grid.xxs),
                ],
                Expanded(
                  child: Semantics(
                    button: true,
                    label: resolvedHint,
                    child: GestureDetector(
                      key: const ValueKey('collapsed-composer-input'),
                      behavior: HitTestBehavior.opaque,
                      onTap: () => _runComposerAction(onExpand),
                      child: Padding(
                        padding: EdgeInsets.symmetric(
                          vertical: hasDraft
                              ? Grid.half
                              : keyboardToolbar
                              ? 0
                              : Grid.half,
                          horizontal: keyboardToolbar || hasDraft
                              ? Grid.half
                              : 0,
                        ),
                        child: Align(
                          alignment: Alignment.centerLeft,
                          child: hasDraft
                              ? ConstrainedBox(
                                  constraints: BoxConstraints(
                                    maxHeight:
                                        MediaQuery.sizeOf(context).height / 2,
                                  ),
                                  child: SingleChildScrollView(
                                    primary: false,
                                    child: controller.bindings.isEmpty
                                        ? inactiveText
                                        : Text.rich(
                                            controller.buildTextSpan(
                                              context: context,
                                              style: inactiveText.style,
                                              withComposing: false,
                                            ),
                                          ),
                                  ),
                                )
                              : inactiveText,
                        ),
                      ),
                    ),
                  ),
                ),
                if (keyboardToolbar) ...[
                  _IosEmptyComposerActions(
                    onEmoji: onEmoji,
                    enabled: !readOnly,
                  ),
                ] else ...[
                  const SizedBox(width: Grid.xxs),
                  _SendButton(
                    isDisabled: !canSend || hasPendingUploads,
                    isSending: isSending,
                    onTap: onSend,
                  ),
                ],
              ],
            ),
          ),
        if (!keyboardToolbar)
          _ExpandedComposerActionsMotion(
            animation: expansionAnimation,
            isExpanded: isExpanded,
            child: Column(
              children: [
                const SizedBox(height: Grid.xxs),
                Row(
                  children: [
                    _AttachmentTrigger(
                      surface: attachmentSurface,
                      formattingOpen: formattingOpen,
                      onTap: (triggerContext) {
                        if (formattingOpen) {
                          onCloseFormatting();
                        } else {
                          onAttachmentTap(triggerContext);
                        }
                      },
                    ),
                    const SizedBox(width: Grid.half),
                    Expanded(
                      child: AnimatedSwitcher(
                        duration: motionDuration,
                        switchInCurve: Curves.easeOutCubic,
                        switchOutCurve: Curves.easeInCubic,
                        layoutBuilder: (currentChild, previousChildren) =>
                            Stack(
                              alignment: Alignment.centerLeft,
                              children: [...previousChildren, ?currentChild],
                            ),
                        child: formattingOpen
                            ? _FormattingToolbar(onFormat: onFormat)
                            : Row(
                                key: const ValueKey('standard-actions'),
                                children: [
                                  _ComposeAction(
                                    icon: BuzzIcons.atSign,
                                    onTap: onMention,
                                  ),
                                  _ComposeAction(
                                    icon: BuzzIcons.hash,
                                    onTap: onChannel,
                                  ),
                                  _ComposeAction(
                                    icon: BuzzIcons.smilePlus,
                                    onTap: onEmoji,
                                  ),
                                  _ComposeAction(
                                    icon: BuzzIcons.aLargeSmall,
                                    onTap: onOpenFormatting,
                                  ),
                                  const Spacer(),
                                  _SendButton(
                                    isDisabled: !canSend || hasPendingUploads,
                                    isSending: isSending,
                                    onTap: onSend,
                                  ),
                                ],
                              ),
                      ),
                    ),
                  ],
                ),
              ],
            ),
          ),
      ],
    );
    Widget withControls(Widget body) => _IosComposerControls(
      showSend:
          controller.text.isNotEmpty ||
          attachments.isNotEmpty ||
          hasPendingUploads ||
          isSending,
      isSending: isSending,
      canSend: canSend && !hasPendingUploads && !readOnly,
      enabled: !readOnly,
      onAttachments: onAttachmentTap,
      attachmentSurface: attachmentSurface,
      onSend: onSend,
      onVoiceNote: onVoiceNote,
      child: body,
    );
    final android = defaultTargetPlatform == TargetPlatform.android;
    final contentMotionDuration = MediaQuery.disableAnimationsOf(context)
        ? Duration.zero
        : const Duration(milliseconds: 140);
    final content = ClipRect(
      child: AnimatedSwitcher(
        key: const ValueKey('composer-content-morph'),
        duration: contentMotionDuration,
        switchInCurve: Curves.easeOutCubic,
        switchOutCurve: Curves.easeOutCubic,
        layoutBuilder: (currentChild, previousChildren) => Stack(
          alignment: Alignment.bottomCenter,
          children: [...previousChildren, ?currentChild],
        ),
        transitionBuilder: (child, animation) => FadeTransition(
          opacity: animation,
          child: SizeTransition(
            sizeFactor: animation,
            alignment: Alignment.bottomCenter,
            child: child,
          ),
        ),
        child: voiceNoteRecorder == null
            ? (android ? withControls(composerContent) : composerContent)
            : KeyedSubtree(
                key: const ValueKey('composer-voice-note-content'),
                child: voiceNoteRecorder!,
              ),
      ),
    );
    return AnimatedBuilder(
      animation: Listenable.merge([expansionAnimation, recordingTransition]),
      child: content,
      builder: (context, child) {
        final progress = expansionAnimation.value.clamp(0.0, 1.0).toDouble();
        final usesCapsule =
            !hasDraft && attachments.isEmpty && uploadError == null;
        final composerRadius = _usesMobileComposer && usesCapsule
            ? Radii.full
            : Radii.dialog + Grid.quarter * (1 - progress);
        final radius = BorderRadius.lerp(
          BorderRadius.circular(composerRadius),
          BorderRadius.circular(Radii.full),
          Curves.easeInOutCubic.transform(recordingTransition.value),
        )!;
        final usesIosConcentricSurface = _usesMobileComposer;
        final voiceNoteInsetProgress = hasVoiceNoteAttachment
            ? 1.0
            : recordingTransition.value;
        // Both draft presentations include four points around the text.
        final messageInsets =
            defaultTargetPlatform != TargetPlatform.android &&
            (hasDraft || (!keyboardToolbar && isExpanded)) &&
            voiceNoteRecorder == null &&
            voiceNoteInsetProgress == 0;
        final composer = KeyedSubtree(
          key: surfaceKey,
          child: Container(
            key: const ValueKey('composer-surface'),
            decoration: BoxDecoration(
              color: defaultTargetPlatform == TargetPlatform.iOS
                  ? Colors.transparent
                  : context.colors.surfaceContainerHighest,
              borderRadius: radius,
              border: Border.all(
                color: Colors.black.withValues(alpha: 0.04),
                width: 1,
              ),
            ),
            padding: EdgeInsets.symmetric(
              horizontal:
                  (messageInsets
                      ? messageBubbleHorizontalInset - Grid.half - 1
                      : Grid.xxs) +
                  Grid.half * voiceNoteInsetProgress,
              vertical:
                  (messageInsets
                      ? messageBubbleVerticalInset - Grid.half - 1
                      : usesIosConcentricSurface
                      ? 5
                      : Grid.xxs) +
                  Grid.half * voiceNoteInsetProgress,
            ),
            child: child,
          ),
        );
        if (!usesIosConcentricSurface) {
          return _withRemoveAction(context, composer);
        }
        final iosComposer = ConcentricSheetSurface(
          key: const ValueKey('composer-ios-concentric-surface'),
          animateGeometry: true,
          enabled: true,
          usesGlass: true,
          capsule: usesCapsule,
          color: context.colors.surfaceContainerHighest,
          padding: EdgeInsets.zero,
          providesSheetSurface: false,
          minimumRadius: radius.topLeft.x,
          contentClipRadius: radius.topLeft.x,
          child: composer,
        );
        if (android ||
            voiceNoteRecorder != null ||
            recordingTransition.value > 0.001) {
          return _withRemoveAction(context, iosComposer);
        }
        return withControls(_withRemoveAction(context, iosComposer));
      },
    );
  }

  Widget _withHeightMotion(Widget field) => resizeDuration == Duration.zero
      ? KeyedSubtree(
          key: const ValueKey('composer-text-height-motion'),
          child: field,
        )
      : AnimatedSize(
          key: const ValueKey('composer-text-height-motion'),
          alignment: Alignment.topCenter,
          duration: resizeDuration,
          curve: Curves.easeOutCubic,
          child: field,
        );

  Widget _withRemoveAction(BuildContext context, Widget composer) => Column(
    mainAxisSize: MainAxisSize.min,
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      AnimatedSwitcher(
        duration: MediaQuery.disableAnimationsOf(context)
            ? Duration.zero
            : const Duration(milliseconds: 150),
        transitionBuilder: (child, animation) => SizeTransition(
          sizeFactor: animation,
          alignment: Alignment.bottomCenter,
          child: FadeTransition(opacity: animation, child: child),
        ),
        child:
            removeEmptyEdit == null ||
                canSend ||
                hasPendingUploads ||
                isSending ||
                voiceNoteRecorder != null
            ? const SizedBox.shrink()
            : Center(
                child: _RemoveQueuedMessageButton(onPressed: removeEmptyEdit!),
              ),
      ),
      composer,
    ],
  );

  Widget _buildTextField(BuildContext context) {
    return Actions(
      actions: {
        UndoTextIntent: _ComposerHistoryAction<UndoTextIntent>(controller),
        RedoTextIntent: _ComposerHistoryAction<RedoTextIntent>(controller),
      },
      child: Focus(
        canRequestFocus: false,
        skipTraversal: true,
        onKeyEvent: onKeyEvent,
        child: _buildEditableField(context),
      ),
    );
  }

  Widget _buildEditableField(BuildContext context) {
    return TextField(
      onTap: onTextTap,
      controller: controller,
      focusNode: focusNode,
      readOnly: readOnly,
      inputFormatters: [_ComposerChipEditingFormatter(controller)],
      keyboardType: TextInputType.multiline,
      textCapitalization: TextCapitalization.sentences,
      textInputAction: TextInputAction.newline,
      contextMenuBuilder: contextMenuBuilder,
      // Flutter's Cupertino magnifier rebuilds its overlay on every
      // selection-handle update. Keep the iOS handles and native edit menu,
      // but let the handles track the finger directly here.
      magnifierConfiguration: defaultTargetPlatform == TargetPlatform.iOS
          ? TextMagnifierConfiguration.disabled
          : null,
      stylusHandwritingEnabled: stylusHandwritingEnabledFor(controller.text),
      contentInsertionConfiguration: ContentInsertionConfiguration(
        allowedMimeTypes: _pastedImageMimeTypes,
        onContentInserted: onContentInserted,
      ),
      minLines: 1,
      maxLines: 5,
      style: textStyle,
      decoration: InputDecoration(
        hintText: resolvedHint,
        hintMaxLines: 1,
        hintStyle: textStyle.copyWith(color: context.colors.onSurfaceVariant),
        border: InputBorder.none,
        enabledBorder: InputBorder.none,
        focusedBorder: InputBorder.none,
        contentPadding: EdgeInsets.symmetric(
          horizontal: Grid.half,
          vertical: keyboardToolbar && controller.text.isEmpty ? 0 : Grid.half,
        ),
        isDense: true,
      ),
    );
  }
}

class _ExpandedComposerActionsMotion extends StatelessWidget {
  final Animation<double> animation;
  final bool isExpanded;
  final Widget child;

  const _ExpandedComposerActionsMotion({
    required this.animation,
    required this.isExpanded,
    required this.child,
  });

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: animation,
      child: child,
      builder: (context, child) {
        final value = animation.value;
        final progress = value.clamp(0.0, 1.0).toDouble();
        return ClipRect(
          child: Align(
            alignment: Alignment.topCenter,
            heightFactor: value,
            child: IgnorePointer(
              ignoring: !isExpanded,
              child: Opacity(
                opacity: progress,
                child: Transform.translate(
                  offset: Offset(0, Grid.xxs * (1 - progress)),
                  child: child,
                ),
              ),
            ),
          ),
        );
      },
    );
  }
}

/// Drag the compose bar downward to put the keyboard away.
///
/// Continues the gesture the message list starts: once your finger reaches the
/// composer, keep pulling down and the keyboard goes with it. Uses a raw
/// [Listener] rather than a `GestureDetector` on purpose — a gesture recognizer
/// here would enter the arena against the `TextField` and could steal taps,
/// caret placement, and selection drags. A [Listener] only observes.
class _DragDownToDismissKeyboard extends HookWidget {
  final Widget child;

  const _DragDownToDismissKeyboard({required this.child});

  @override
  Widget build(BuildContext context) {
    // A ref, not state: pointer travel must not rebuild the composer, which
    // would churn the TextField mid-gesture.
    final downwardTravel = useRef(0.0);
    final startedInEditable = useRef(false);

    return Listener(
      onPointerDown: (event) {
        downwardTravel.value = 0;
        final hitTest = HitTestResult();
        RendererBinding.instance.hitTestInView(
          hitTest,
          event.position,
          event.viewId,
        );
        startedInEditable.value = hitTest.path.any(
          (entry) => entry.target is RenderEditable,
        );
      },
      onPointerCancel: (_) {
        downwardTravel.value = 0;
        startedInEditable.value = false;
      },
      onPointerUp: (_) {
        downwardTravel.value = 0;
        startedInEditable.value = false;
      },
      onPointerMove: (event) {
        if (startedInEditable.value) return;
        final dy = event.delta.dy;
        if (dy <= 0) {
          downwardTravel.value = 0;
          return;
        }
        downwardTravel.value += dy;
        if (downwardTravel.value < keyboardDismissDragThreshold) return;
        downwardTravel.value = 0;
        dismissKeyboard(context);
      },
      child: child,
    );
  }
}

class _RemoveQueuedMessageButton extends StatelessWidget {
  const _RemoveQueuedMessageButton({required this.onPressed});
  final VoidCallback onPressed;

  @override
  Widget build(BuildContext context) {
    final ios = defaultTargetPlatform == TargetPlatform.iOS;
    return TextButton(
      style: TextButton.styleFrom(
        padding: EdgeInsets.zero,
        foregroundColor: context.colors.onSurface,
        minimumSize: const Size(0, 44),
      ),
      onPressed: onPressed,
      child: ConcentricSheetSurface(
        enabled: ios,
        usesGlass: ios,
        capsule: true,
        minimumRadius: Radii.full,
        padding: EdgeInsets.zero,
        providesSheetSurface: false,
        child: DecoratedBox(
          decoration: ShapeDecoration(
            color: ios
                ? Colors.transparent
                : context.colors.surfaceContainerHighest,
            shape: const StadiumBorder(),
          ),
          child: Padding(
            padding: const EdgeInsetsDirectional.fromSTEB(10, 7, 12, 7),
            child: Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                const Icon(BuzzIcons.x, size: 16),
                const SizedBox(width: 6),
                const Flexible(child: Text('Remove queued message')),
              ],
            ),
          ),
        ),
      ),
    );
  }
}
