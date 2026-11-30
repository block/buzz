part of '../compose_bar.dart';

/// Actions share the glass surface with the message field.
class _IosComposerControls extends StatelessWidget {
  const _IosComposerControls({
    required this.dictationTurns,
    required this.reducedMotion,
    required this.child,
    required this.showSend,
    required this.draft,
    required this.onEmoji,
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
  final String draft;
  final VoidCallback onEmoji;
  final Animation<double> dictationTurns;
  final bool reducedMotion;
  final bool showSend, isSending, canSend, enabled;
  final ValueChanged<BuildContext> onAttachments;
  final VoidCallback onSend, onVoiceNote;

  @override
  Widget build(BuildContext context) => TextFieldTapRegion(
    child: LayoutBuilder(
      builder: (context, constraints) {
        final transitionDuration = reducedMotion
            ? Duration.zero
            : const Duration(milliseconds: 160);
        const buttonWidth = 32.0;
        const leading = buttonWidth + 2;
        const trailing = 2 * buttonWidth + Grid.xxs + 2;
        final inlineWidth = math.max(
          0.0,
          constraints.maxWidth -
              2 * Grid.half -
              leading -
              trailing -
              Grid.half * 2,
        );
        return HookBuilder(
          builder: (context) {
            final direction = Directionality.of(context);
            final scaler = MediaQuery.textScalerOf(context);
            final stacked = useMemoized(
              () => _draftWraps(draft, inlineWidth, direction, scaler),
              [draft, inlineWidth, direction, scaler],
            );
            final field = Padding(
              // Lay out at the destination width once. Animating the width
              // would rewrap the paragraph on every frame of a paste.
              padding: EdgeInsets.only(
                left: Grid.half + (stacked ? 0 : leading),
                right: Grid.half + (stacked ? 0 : trailing),
                top: Grid.half,
                bottom: Grid.half + (stacked ? buttonWidth : 0),
              ),
              child: TweenAnimationBuilder<double>(
                tween: Tween(end: stacked ? 0.0 : leading),
                duration: transitionDuration,
                curve: Curves.easeOutCubic,
                builder: (context, x, field) => Transform.translate(
                  offset: Offset(x - (stacked ? 0 : leading), 0),
                  child: field,
                ),
                child: ConstrainedBox(
                  constraints: const BoxConstraints(minHeight: buttonWidth),
                  child: Align(alignment: Alignment.centerLeft, child: child),
                ),
              ),
            );
            return Stack(
              key: const ValueKey('ios-composer-controls'),
              children: [
                if (reducedMotion)
                  field
                else
                  AnimatedSize(
                    duration: transitionDuration,
                    curve: Curves.easeOutCubic,
                    alignment: Alignment.topCenter,
                    child: field,
                  ),
                Positioned(
                  left: 0,
                  bottom: 0,
                  child: Center(
                    child: _AttachmentTrigger(
                      turns: dictationTurns,
                      key: const ValueKey('ios-composer-plus'),
                      size: 40,
                      enabled: enabled,
                      surface: attachmentSurface,
                      formattingOpen: false,
                      onTap: onAttachments,
                    ),
                  ),
                ),
                Positioned(
                  right: 40,
                  bottom: 0,
                  width: 40,
                  child: Center(
                    child: SizedBox.square(
                      dimension: 40,
                      child: IconButton(
                        tooltip: 'Emoji',
                        style: _composerIconStyle,
                        icon: const Icon(BuzzIcons.smilePlus, size: 22),
                        onPressed: enabled ? onEmoji : null,
                      ),
                    ),
                  ),
                ),
                Positioned(
                  right: 0,
                  bottom: 0,
                  width: 40,
                  child: Center(
                    child: SizedBox.square(
                      dimension: 40,
                      child: AnimatedSwitcher(
                        duration: transitionDuration,
                        switchInCurve: Curves.easeOutCubic,
                        transitionBuilder: (child, animation) => FadeTransition(
                          opacity: animation,
                          child: ScaleTransition(
                            scale: animation,
                            child: child,
                          ),
                        ),
                        layoutBuilder: (current, previous) => Stack(
                          alignment: Alignment.center,
                          children: [
                            for (final outgoing in previous)
                              ExcludeSemantics(
                                child: IgnorePointer(child: outgoing),
                              ),
                            ?current,
                          ],
                        ),
                        child: showSend
                            ? IosGlassNavigationButton(
                                icon: IosGlassNavigationIcon.send,
                                semanticLabel: 'Send',
                                width: 40,
                                height: 40,
                                controlSize: 32,
                                iconSize: 22,
                                backgroundColor: context.colors.primary,
                                foregroundColor: context.colors.onPrimary,
                                isBusy: isSending,
                                onPressed: canSend && !isSending
                                    ? onSend
                                    : null,
                              )
                            : IconButton(
                                tooltip: 'Dictate',
                                style: _composerIconStyle,
                                icon: const Icon(BuzzIcons.mic, size: 22),
                                onPressed: enabled ? onVoiceNote : null,
                              ),
                      ),
                    ),
                  ),
                ),
              ],
            );
          },
        );
      },
    ),
  );
}

// Most long drafts already wrap in their first few words. Measure the rest
// only if the prefix fits, including for narrow glyphs and combining marks.
bool _draftWraps(
  String draft,
  double width,
  TextDirection direction,
  TextScaler scaler,
) {
  bool wraps(String text) {
    if (text.contains('\n')) return true;
    final painter = TextPainter(
      text: TextSpan(text: text, style: messageBodyTextStyle),
      textDirection: direction,
      textScaler: scaler,
      maxLines: 1,
    )..layout(maxWidth: width);
    final result = painter.didExceedMaxLines;
    painter.dispose();
    return result;
  }

  if (draft.length > 256 && wraps(draft.substring(0, 256))) return true;
  return wraps(draft);
}

const _composerIconStyle = ButtonStyle(
  padding: WidgetStatePropertyAll(EdgeInsets.zero),
  backgroundColor: WidgetStatePropertyAll(Colors.transparent),
  overlayColor: WidgetStatePropertyAll(Colors.transparent),
  shadowColor: WidgetStatePropertyAll(Colors.transparent),
  side: WidgetStatePropertyAll(BorderSide.none),
  splashFactory: NoSplash.splashFactory,
);
