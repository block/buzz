part of '../compose_bar.dart';

bool _androidMediaPickerOpen(_AttachmentSurface surface) =>
    defaultTargetPlatform == TargetPlatform.android &&
    (surface == _AttachmentSurface.camera ||
        surface == _AttachmentSurface.photos);

/// Height of the conversation fade behind the composer with the keyboard up.
const _keyboardUpBackdropHeight = 100.0;

class _ComposerDockFrame extends HookWidget {
  final Animation<double> expansionAnimation;
  final bool forceFullWidth;
  final bool hasDraft;
  final bool mediaPickerOpen;
  final Widget child;

  const _ComposerDockFrame({
    required this.expansionAnimation,
    required this.forceFullWidth,
    required this.hasDraft,
    required this.mediaPickerOpen,
    required this.child,
  });

  @override
  Widget build(BuildContext context) {
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    final expandDock = forceFullWidth || mediaPickerOpen;
    final widthTransition = useAnimationController(
      duration: reducedMotion
          ? Duration.zero
          : const Duration(milliseconds: 200),
      reverseDuration: reducedMotion
          ? Duration.zero
          : const Duration(milliseconds: 140),
      initialValue: expandDock ? 1 : 0,
    );
    useEffect(() {
      if (expandDock) {
        widthTransition.value = math.max(
          widthTransition.value,
          expansionAnimation.value.clamp(0.0, 1.0),
        );
        widthTransition.forward();
      } else {
        widthTransition.reverse();
      }
      return null;
    }, [expandDock, reducedMotion]);
    const compactVerticalOffset = Grid.twelve + Grid.quarter;
    final visibleBottomGutter = math.max(
      Grid.twelve,
      MediaQuery.viewPaddingOf(context).bottom +
          Grid.xxs -
          compactVerticalOffset,
    );
    final recordingGutterDelta = visibleBottomGutter - Grid.twelve;
    final appView = View.of(context);
    final restingBackdropHeight = mobileTabFooterBackdropHeight(context);
    // The fade gives up one point per point of keyboard travel until it
    // reaches its keyboard-up height, so it is continuous while the keyboard
    // opens, closes or changes height. Clamping here also means the dock only
    // rebuilds while the fade is actually changing.
    final fadeTravel = restingBackdropHeight - _keyboardUpBackdropHeight;
    double fadeInset(double physicalInset) =>
        math.min(physicalInset / appView.devicePixelRatio, fadeTravel);
    final keyboardFadeInset = useState(fadeInset(appView.viewInsets.bottom));
    useEffect(() {
      final observer = _ComposerKeyboardMetricsObserver(
        view: appView,
        onKeyboardShown: () {},
        onKeyboardHidden: () {},
        // View insets are physical pixels; the fade is logical.
        onKeyboardInsetChanged: (inset) =>
            keyboardFadeInset.value = fadeInset(inset),
      );
      WidgetsBinding.instance.addObserver(observer);
      return () {
        WidgetsBinding.instance.removeObserver(observer);
        observer.dispose();
      };
    }, [appView, fadeTravel]);
    final backdropHeight = restingBackdropHeight - keyboardFadeInset.value;
    return Stack(
      clipBehavior: Clip.none,
      children: [
        Positioned(
          key: const ValueKey('composer-footer-gradient'),
          left: 0,
          right: 0,
          bottom: 0,
          height: backdropHeight,
          child: IgnorePointer(
            child: MobileTabFooterBackdrop(height: backdropHeight),
          ),
        ),
        Padding(
          padding: EdgeInsets.only(
            left: composerHorizontalGutter,
            right: composerHorizontalGutter,
            bottom: MediaQuery.viewPaddingOf(context).bottom + Grid.xxs,
          ),
          child: Align(
            heightFactor: 1,
            alignment: Alignment.bottomCenter,
            child: AnimatedBuilder(
              animation: Listenable.merge([
                expansionAnimation,
                widthTransition,
              ]),
              child: child,
              builder: (context, child) {
                final widthProgress = math.max(
                  expansionAnimation.value.clamp(0.0, 1.0),
                  widthTransition.value,
                );
                final expansionProgress = expansionAnimation.value.clamp(
                  0.0,
                  1.0,
                );
                final compactPositionProgress = 1 - expansionProgress;
                return Transform.translate(
                  key: const ValueKey('composer-position-transition'),
                  offset: Offset(
                    0,
                    compactVerticalOffset * compactPositionProgress,
                  ),
                  child: Padding(
                    key: const ValueKey('composer-recording-outer-gutter'),
                    padding: EdgeInsets.symmetric(
                      horizontal: forceFullWidth
                          ? recordingGutterDelta * compactPositionProgress
                          : hasDraft
                          ? 0
                          : closedComposerExtraInset *
                                (defaultTargetPlatform == TargetPlatform.android
                                    ? 1 - widthProgress
                                    : compactPositionProgress),
                    ),
                    child: FractionallySizedBox(
                      key: const ValueKey('composer-width-transition'),
                      widthFactor: hasDraft
                          ? 1
                          : collapsedComposerWidthFactor +
                                (1 - collapsedComposerWidthFactor) *
                                    widthProgress,
                      child: child,
                    ),
                  ),
                );
              },
            ),
          ),
        ),
      ],
    );
  }
}

class _ComposerOverlayPortal extends StatelessWidget {
  final bool suppressed;
  final OverlayPortalController controller;
  final ValueListenable<_AttachmentSurface> attachmentSurface;
  final bool reducedMotion;
  final Widget Function(_AttachmentSurface surface) buildOverlayPanel;
  final VoidCallback onDismissAttachmentSurface;
  final Widget child;

  const _ComposerOverlayPortal({
    this.suppressed = false,
    required this.controller,
    required this.attachmentSurface,
    required this.reducedMotion,
    required this.buildOverlayPanel,
    required this.onDismissAttachmentSurface,
    required this.child,
  });

  @override
  Widget build(BuildContext context) {
    return OverlayPortal.overlayChildLayoutBuilder(
      controller: controller,
      overlayChildBuilder: (context, layoutInfo) {
        if (suppressed) return const SizedBox.shrink();
        final composerOrigin = MatrixUtils.transformPoint(
          layoutInfo.childPaintTransform,
          Offset.zero,
        );
        return ValueListenableBuilder<_AttachmentSurface>(
          valueListenable: attachmentSurface,
          builder: (context, surface, _) {
            final surfaceDuration = reducedMotion
                ? Duration.zero
                : Duration(
                    milliseconds:
                        surface == _AttachmentSurface.camera ||
                            surface == _AttachmentSurface.photos
                        ? 320
                        : 250,
                  );
            final expandedSurfaceCoversComposer =
                surface == _AttachmentSurface.camera ||
                surface == _AttachmentSurface.photos;
            final surfaceLeft = expandedSurfaceCoversComposer
                ? Grid.twelve
                : composerOrigin.dx;
            final surfaceWidth = expandedSurfaceCoversComposer
                ? layoutInfo.overlaySize.width - (Grid.twelve * 2)
                : layoutInfo.childSize.width;
            final overlayAnchorY =
                composerOrigin.dy +
                (expandedSurfaceCoversComposer
                    ? layoutInfo.childSize.height + Grid.twelve
                    : 0);
            return Stack(
              children: [
                if (surface != _AttachmentSurface.closed)
                  Positioned(
                    left: 0,
                    top: 0,
                    right: 0,
                    height: composerOrigin.dy,
                    child: ExcludeSemantics(
                      child: GestureDetector(
                        key: const ValueKey('attachment-dismiss-barrier'),
                        behavior: HitTestBehavior.opaque,
                        onTap: onDismissAttachmentSurface,
                      ),
                    ),
                  ),
                AnimatedPositioned(
                  duration: surfaceDuration,
                  curve:
                      surface == _AttachmentSurface.camera ||
                          surface == _AttachmentSurface.photos
                      ? const Cubic(0.34, 1.25, 0.64, 1)
                      : const Cubic(0.22, 1, 0.36, 1),
                  left: surfaceLeft,
                  bottom: layoutInfo.overlaySize.height - overlayAnchorY,
                  width: surfaceWidth,
                  child: ConstrainedBox(
                    // The suggestions grow upward from the composer, so cap
                    // them at the space above it. A short view, such as
                    // landscape with the keyboard up, then keeps the top row
                    // on screen instead of honoring a reserved height.
                    constraints: BoxConstraints(
                      maxHeight: surface == _AttachmentSurface.closed
                          ? math.max(
                              0,
                              overlayAnchorY -
                                  MediaQuery.paddingOf(context).top,
                            )
                          : double.infinity,
                    ),
                    child: ClipRect(
                      child: Padding(
                        padding: const EdgeInsets.only(bottom: Grid.xxs),
                        child: buildOverlayPanel(surface),
                      ),
                    ),
                  ),
                ),
              ],
            );
          },
        );
      },
      child: child,
    );
  }
}
