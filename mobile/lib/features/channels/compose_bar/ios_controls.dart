part of '../compose_bar.dart';

/// Keeps text wrapped at its destination width while the glass resizes.
class _IosSendSpace extends InheritedWidget {
  const _IosSendSpace({required this.widthAdjustment, required super.child});
  final double widthAdjustment;
  @override
  bool updateShouldNotify(_IosSendSpace oldWidget) =>
      widthAdjustment != oldWidget.widthAdjustment;
}

/// Actions share the glass surface with the message field.
class _IosComposerControls extends StatelessWidget {
  const _IosComposerControls({
    required this.dictationTurns,
    required this.reducedMotion,
    required this.child,
    required this.draft,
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
  final bool hasAttachments;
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
        const leading = buttonWidth + 2;
        const trailing = 2 * buttonWidth + Grid.xxs + 2;
        final adjustment =
            context
                .dependOnInheritedWidgetOfExactType<_IosSendSpace>()
                ?.widthAdjustment ??
            0;
        final fieldWidth = math.max(0.0, constraints.maxWidth + adjustment);
        final inlineWidth = math.max(
          0.0,
          fieldWidth - leading - trailing - Grid.half * 2,
        );
        return HookBuilder(
          builder: (context) {
            final direction = Directionality.of(context);
            final scaler = MediaQuery.textScalerOf(context);
            final stacked = useMemoized(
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
            final field = Padding(
              key: useMemoized(() => GlobalKey()),
              // Lay out at the destination width once. Animating the width
              // would rewrap the paragraph on every frame of a paste.
              padding: EdgeInsets.only(
                left: stacked ? 0 : leading,
                right: stacked ? 0 : trailing,
                bottom: stacked ? buttonWidth : 0,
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
                ClipRect(
                  child: OverflowBox(
                    fit: OverflowBoxFit.deferToChild,
                    alignment: Alignment.topLeft,
                    minWidth: fieldWidth,
                    maxWidth: fieldWidth,
                    child: reducedMotion || hasAttachments
                        ? field
                        : AnimatedSize(
                            duration: transitionDuration,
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
                  right: buttonWidth + Grid.xxs,
                  bottom: 0,
                  width: buttonWidth,
                  child: Center(
                    child: SizedBox.square(
                      dimension: buttonWidth,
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
                  width: buttonWidth,
                  child: Center(
                    child: SizedBox.square(
                      dimension: buttonWidth,
                      child: IconButton(
                        tooltip: 'Dictate',
                        style: _composerIconStyle,
                        icon: const Icon(BuzzIcons.mic, size: 22),
                        onPressed: enabled ? onVoiceNote : null,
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
