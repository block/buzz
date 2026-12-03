part of '../compose_bar.dart';

extension _AndroidComposerLayout on _ComposeBarLayout {
  Widget _buildAndroidBar(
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
                _AndroidEmptyComposerActions(
                  onEmoji: onEmoji,
                  enabled: !readOnly,
                ),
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
                  _AndroidEmptyComposerActions(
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
    Widget withControls(Widget body) => _AndroidComposerControls(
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
}

class _AndroidComposerControls extends StatelessWidget {
  const _AndroidComposerControls({
    required this.child,
    required this.showSend,
    required this.isSending,
    required this.canSend,
    required this.enabled,
    required this.onAttachments,
    required this.attachmentSurface,
    required this.onSend,
    required this.onVoiceNote,
  });
  final _AttachmentSurface attachmentSurface;
  final Widget child;
  final bool showSend, isSending, canSend, enabled;
  final ValueChanged<BuildContext> onAttachments;
  final VoidCallback onSend, onVoiceNote;

  @override
  Widget build(BuildContext context) => TextFieldTapRegion(
    child: Row(
      key: const ValueKey('ios-composer-controls'),
      crossAxisAlignment: CrossAxisAlignment.end,
      children: [
        _AttachmentTrigger(
          key: const ValueKey('ios-composer-plus'),
          size: defaultTargetPlatform == TargetPlatform.android ? 32 : 40,
          enabled: enabled,
          surface: attachmentSurface,
          formattingOpen: false,
          onTap: onAttachments,
        ),
        SizedBox(
          width: defaultTargetPlatform == TargetPlatform.android ? 2 : 8,
        ),
        Expanded(child: child),
        if (defaultTargetPlatform == TargetPlatform.android)
          TweenAnimationBuilder<double>(
            tween: Tween(end: showSend ? 1.0 : 0.0),
            duration: MediaQuery.disableAnimationsOf(context)
                ? Duration.zero
                : const Duration(milliseconds: 160),
            curve: Curves.easeInOutCubic,
            builder: (context, progress, button) => SizedBox(
              width: (_SendButton.size + 8) * progress,
              height: _SendButton.size,
              child: progress == 0
                  ? null
                  : Stack(
                      clipBehavior: Clip.none,
                      children: [
                        Positioned(
                          right: 0,
                          child: Transform.scale(
                            scale: progress,
                            child: button,
                          ),
                        ),
                      ],
                    ),
            ),
            child: ExcludeSemantics(
              excluding: !showSend,
              child: IgnorePointer(
                ignoring: !showSend,
                child: _SendButton(
                  isDisabled: !canSend,
                  isSending: isSending,
                  onTap: onSend,
                ),
              ),
            ),
          )
        else ...[
          const SizedBox(width: 8),
          IosGlassNavigationButton(
            icon: showSend
                ? IosGlassNavigationIcon.send
                : IosGlassNavigationIcon.microphone,
            semanticLabel:
                defaultTargetPlatform == TargetPlatform.android && isSending
                ? 'Sending message'
                : showSend
                ? 'Send'
                : 'Dictate',
            width: 40,
            height: 40,
            controlSize: 40,
            iconSize: showSend ? 18 : 20,
            isBusy: isSending,
            backgroundColor: showSend
                ? (canSend && !isSending
                      ? ChatColors.of(context).outgoing
                      : context.colors.surfaceContainerHighest)
                : null,
            foregroundColor: showSend
                ? (canSend && !isSending
                      ? ChatColors.of(context).foreground
                      : context.colors.onSurfaceVariant)
                : context.colors.onSurface,
            onPressed: showSend
                ? (canSend && !isSending ? onSend : null)
                : (enabled ? onVoiceNote : null),
          ),
        ],
      ],
    ),
  );
}

class _AndroidEmptyComposerActions extends StatelessWidget {
  const _AndroidEmptyComposerActions({
    required this.onEmoji,
    required this.enabled,
  });
  final VoidCallback onEmoji;
  final bool enabled;

  @override
  Widget build(BuildContext context) => TextFieldTapRegion(
    child: Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        for (final action in [('Emoji', BuzzIcons.smilePlus, onEmoji)])
          SizedBox(
            width: defaultTargetPlatform == TargetPlatform.android ? 32 : 28,
            height: defaultTargetPlatform == TargetPlatform.android ? 32 : 28,
            child: IconButton(
              tooltip: action.$1,
              style: defaultTargetPlatform == TargetPlatform.android
                  ? _composerIconStyle
                  : null,
              padding: EdgeInsets.zero,
              icon: Icon(
                action.$2,
                size: defaultTargetPlatform == TargetPlatform.android ? 24 : 20,
              ),
              onPressed: enabled ? action.$3 : null,
            ),
          ),
      ],
    ),
  );
}
