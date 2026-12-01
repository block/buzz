part of '../compose_bar.dart';

/// Separate attachment and send circles flank the iOS text capsule.
class _IosComposerControls extends StatelessWidget {
  const _IosComposerControls({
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

class _IosEmptyComposerActions extends StatelessWidget {
  const _IosEmptyComposerActions({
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

const _composerIconStyle = ButtonStyle(
  padding: WidgetStatePropertyAll(EdgeInsets.zero),
  backgroundColor: WidgetStatePropertyAll(Colors.transparent),
  overlayColor: WidgetStatePropertyAll(Colors.transparent),
  shadowColor: WidgetStatePropertyAll(Colors.transparent),
  side: WidgetStatePropertyAll(BorderSide.none),
  splashFactory: NoSplash.splashFactory,
);
