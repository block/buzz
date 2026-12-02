part of '../compose_bar.dart';

const _iosComposerRowGap = 4.0;

/// Actions share the glass surface with the message field.
class _IosComposerControls extends StatelessWidget {
  const _IosComposerControls({
    required this.isExpanded,
    required this.expansion,
    required this.dictationTurns,
    required this.reducedMotion,
    required this.child,
    required this.draft,
    required this.showSend,
    required this.onSend,
    required this.isSending,
    required this.hasAttachments,
    required this.textStyle,
    required this.onEmoji,
    required this.enabled,
    required this.onAttachments,
    required this.attachmentSurface,
    required this.onVoiceNote,
  });
  final _AttachmentSurface attachmentSurface;
  final Widget child;
  final String draft;
  final bool showSend;
  final bool isSending;
  final VoidCallback? onSend;
  final bool hasAttachments;
  final bool isExpanded;
  final double expansion;
  final TextStyle textStyle;
  final VoidCallback onEmoji;
  final Animation<double> dictationTurns;
  final bool reducedMotion;
  final bool enabled;
  final ValueChanged<BuildContext> onAttachments;
  final VoidCallback onVoiceNote;

  @override
  Widget build(BuildContext context) => TextFieldTapRegion(
    child: LayoutBuilder(
      builder: (context, constraints) {
        final transitionDuration = reducedMotion
            ? Duration.zero
            : const Duration(milliseconds: 160);
        const buttonWidth = 32.0;
        // The smile outline sits 6 pt inside its button. Send fills its circle.
        const leadingStep = buttonWidth + Grid.xxs;
        const trailingStep = leadingStep + 6;
        const leading = leadingStep + buttonWidth + 2;
        final trailing = buttonWidth + 2 + (showSend ? trailingStep : 0);
        final fieldWidth = constraints.maxWidth;
        final inlineWidth = math.max(
          0.0,
          fieldWidth - leading - trailing - Grid.half * 2,
        );
        return HookBuilder(
          builder: (context) {
            final direction = Directionality.of(context);
            final scaler = MediaQuery.textScalerOf(context);
            final wraps = useMemoized(
              () =>
                  hasAttachments ||
                  _draftWraps(draft, inlineWidth, direction, scaler, textStyle),
              [
                hasAttachments,
                draft,
                inlineWidth,
                direction,
                scaler,
                textStyle,
              ],
            );
            final rowProgress = wraps ? 1.0 : expansion;
            final stacked = isExpanded || rowProgress > 0;
            final field = Padding(
              key: useMemoized(() => GlobalKey()),
              // Lay out at the destination width once. Animating the width
              // would rewrap the paragraph on every frame of a paste.
              padding: EdgeInsets.only(
                left: stacked ? 0 : leading,
                right: stacked ? 0 : trailing,
                bottom: (buttonWidth + _iosComposerRowGap) * rowProgress,
              ),
              child: Transform.translate(
                offset: Offset(stacked ? leading * (1 - rowProgress) : 0, 0),
                child: ConstrainedBox(
                  constraints: const BoxConstraints(minHeight: buttonWidth),
                  child: Align(alignment: Alignment.centerLeft, child: child),
                ),
              ),
            );
            return Stack(
              key: const ValueKey('ios-composer-controls'),
              children: [
                ClipRect(
                  child: OverflowBox(
                    fit: OverflowBoxFit.deferToChild,
                    alignment: Alignment.topLeft,
                    minWidth: fieldWidth,
                    maxWidth: fieldWidth,
                    child:
                        reducedMotion ||
                            MediaQuery.orientationOf(context) ==
                                Orientation.landscape ||
                            hasAttachments ||
                            (expansion > 0 && expansion < 1)
                        ? field
                        : AnimatedSize(
                            duration: const Duration(milliseconds: 240),
                            curve: Curves.easeOutCubic,
                            alignment: Alignment.topCenter,
                            child: field,
                          ),
                  ),
                ),
                Positioned(
                  left: 0,
                  bottom: 0,
                  child: Center(
                    child: _AttachmentTrigger(
                      turns: dictationTurns,
                      key: const ValueKey('ios-composer-plus'),
                      size: buttonWidth,
                      enabled: enabled,
                      surface: attachmentSurface,
                      formattingOpen: false,
                      onTap: onAttachments,
                    ),
                  ),
                ),
                Positioned(
                  left: leadingStep,
                  bottom: 0,
                  width: buttonWidth,
                  child: Center(
                    child: SizedBox.square(
                      dimension: buttonWidth,
                      child: IconButton(
                        tooltip: 'Emoji',
                        style: _composerIconStyle,
                        icon: const Icon(BuzzIcons.smile, size: 24),
                        onPressed: enabled ? onEmoji : null,
                      ),
                    ),
                  ),
                ),
                AnimatedPositioned(
                  duration: transitionDuration,
                  curve: Curves.easeOutCubic,
                  right: showSend ? trailingStep : 0,
                  bottom: 0,
                  width: buttonWidth,
                  child: Center(
                    child: SizedBox.square(
                      dimension: buttonWidth,
                      child: IconButton(
                        tooltip: 'Dictate',
                        style: _composerIconStyle,
                        icon: const Icon(BuzzIcons.mic, size: 24),
                        onPressed: enabled ? onVoiceNote : null,
                      ),
                    ),
                  ),
                ),
                Positioned(
                  right: 0,
                  bottom: 0,
                  child: IgnorePointer(
                    ignoring: !showSend,
                    child: AnimatedSwitcher(
                      duration: transitionDuration,
                      switchInCurve: Curves.easeOutCubic,
                      transitionBuilder: (child, animation) => FadeTransition(
                        opacity: animation,
                        child: ScaleTransition(scale: animation, child: child),
                      ),
                      child: showSend
                          ? IosGlassNavigationButton(
                              icon: IosGlassNavigationIcon.send,
                              semanticLabel: 'Send',
                              width: buttonWidth,
                              height: buttonWidth,
                              controlSize: buttonWidth,
                              iconSize: 24,
                              backgroundColor: onSend != null
                                  ? ChatColors.of(context).outgoing
                                  : context.colors.surfaceContainerHighest,
                              foregroundColor: onSend != null
                                  ? ChatColors.of(context).foreground
                                  : context.colors.onSurfaceVariant,
                              isBusy: isSending,
                              onPressed: onSend,
                            )
                          : const SizedBox.shrink(),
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
  TextStyle textStyle,
) {
  bool wraps(String text) {
    if (text.contains('\n')) return true;
    final painter = TextPainter(
      text: TextSpan(text: text, style: textStyle),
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
