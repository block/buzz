part of '../media_viewer_page.dart';

class _VideoZoomSurface extends HookWidget {
  const _VideoZoomSurface({
    super.key,
    this.onSwipe,
    this.onPageDrag,
    this.pagingSemanticsActions,
    this.onFillChanged,
    this.filled = false,
    required this.child,
    required this.onTap,
    required this.controlsVisible,
    required this.onInteractionStart,
    required this.onInteractionEnd,
    required this.onDismissStart,
    required this.onDismissUpdate,
    required this.onDismissEnd,
    required this.onDismissCancel,
  });

  final ValueChanged<int>? onSwipe;
  final ValueChanged<double>? onPageDrag;
  final Map<CustomSemanticsAction, VoidCallback>? pagingSemanticsActions;
  final ValueChanged<bool>? onFillChanged;
  final bool filled;
  final Widget child;
  final VoidCallback onTap;
  final bool controlsVisible;
  final VoidCallback onInteractionStart;
  final VoidCallback onInteractionEnd;
  final VoidCallback onDismissStart;
  final ValueChanged<double> onDismissUpdate;
  final ValueChanged<double> onDismissEnd;
  final VoidCallback onDismissCancel;

  @override
  Widget build(BuildContext context) {
    final transform = useTransformationController();
    final transformed = useState(false);
    final displacement = useRef(Offset.zero);
    final dismissGesture = useRef(false);
    final resetStart = useRef(Matrix4.identity());
    final gestureGeneration = useState(0);
    final resetRequest = useRef(0);
    final reset = useAnimationController(
      duration: const Duration(milliseconds: 180),
    );

    useEffect(() {
      void updateTransform() {
        transformed.value = _hasImageTransform(transform.value);
        if (transformed.value && dismissGesture.value) {
          dismissGesture.value = false;
          onDismissCancel();
        }
      }

      void updateReset() {
        transform.value = Matrix4Tween(
          begin: resetStart.value,
          end: Matrix4.identity(),
        ).transform(Curves.easeOutCubic.transform(reset.value));
      }

      transform.addListener(updateTransform);
      reset.addListener(updateReset);
      return () {
        transform.removeListener(updateTransform);
        reset.removeListener(updateReset);
      };
    }, [transform, reset, onDismissCancel]);

    void resetToFit({bool cancelMomentum = false}) {
      final request = ++resetRequest.value;
      reset.stop();
      dismissGesture.value = false;
      onDismissCancel();
      resetStart.value = Matrix4.copy(transform.value);
      void startReset() {
        if (!context.mounted || resetRequest.value != request) return;
        if (MediaQuery.disableAnimationsOf(context)) {
          transform.value = Matrix4.identity();
        } else {
          reset.forward(from: 0);
        }
      }

      if (cancelMomentum) {
        // Dispose the viewer's internal fling animation so it cannot keep
        // moving the shared transform after the double-tap reset.
        gestureGeneration.value++;
        // Wait for that old viewer to dispose before writing the reset,
        // including when reduced motion makes the reset instantaneous.
        WidgetsBinding.instance.addPostFrameCallback((_) => startReset());
      } else {
        startReset();
      }
    }

    final paging = useRef(false);
    final pinching = useRef(false);
    final snapped = useRef(false);
    final fingers = useRef(<int>{});
    void cancelPageDrag() {
      if (!paging.value) return;
      paging.value = false;
      onSwipe?.call(0);
    }

    if (onFillChanged != null) {
      return Semantics(
        container: pagingSemanticsActions != null,
        explicitChildNodes: pagingSemanticsActions != null,
        button: true,
        label: controlsVisible ? 'Hide video controls' : 'Show video controls',
        onTap: onTap,
        customSemanticsActions: pagingSemanticsActions,
        child: Listener(
          onPointerDown: (event) {
            if (fingers.value.isEmpty) {
              pinching.value = false;
              snapped.value = false;
            }
            fingers.value.add(event.pointer);
            if (fingers.value.length > 1) {
              pinching.value = true;
              cancelPageDrag();
              onDismissCancel();
            }
          },
          onPointerUp: (event) => fingers.value.remove(event.pointer),
          onPointerCancel: (event) => fingers.value.remove(event.pointer),
          child: GestureDetector(
            key: const ValueKey('message-media-video-viewer-gesture'),
            behavior: HitTestBehavior.opaque,
            excludeFromSemantics: true,
            onTap: onTap,
            onScaleStart: (details) {
              displacement.value = Offset.zero;
              cancelPageDrag();
              onInteractionStart();
              if (!pinching.value) onDismissStart();
            },
            onScaleUpdate: (details) {
              if (details.pointerCount > 1) {
                cancelPageDrag();
                if (!pinching.value) onDismissCancel();
                pinching.value = true;
                if (!snapped.value &&
                    (filled ? details.scale < 0.90 : details.scale > 1.10)) {
                  snapped.value = true;
                  HapticFeedback.selectionClick();
                  onFillChanged!(!filled);
                }
              } else if (!pinching.value) {
                displacement.value += details.focalPointDelta;
                if (onPageDrag != null &&
                    (paging.value ||
                        displacement.value.dx.abs() >
                            displacement.value.dy.abs())) {
                  if (!paging.value) onDismissCancel();
                  paging.value = true;
                  onPageDrag!(displacement.value.dx);
                } else if (displacement.value.dy.abs() >=
                    displacement.value.dx.abs()) {
                  onDismissUpdate(details.focalPointDelta.dy);
                }
              }
            },
            onScaleEnd: (details) {
              onInteractionEnd();
              final delta = displacement.value;
              if (pinching.value) {
                cancelPageDrag();
                onDismissCancel();
              } else if (paging.value || delta.dx.abs() > delta.dy.abs()) {
                onDismissCancel();
                if (delta.dx.abs() >= 40 ||
                    details.velocity.pixelsPerSecond.dx.abs() >= 500) {
                  onSwipe?.call(delta.dx < 0 ? 1 : -1);
                } else if (paging.value) {
                  onSwipe?.call(0);
                }
                paging.value = false;
              } else {
                onDismissEnd(details.velocity.pixelsPerSecond.dy);
              }
            },
            child: child,
          ),
        ),
      );
    }
    return Semantics(
      button: true,
      label: controlsVisible ? 'Hide video controls' : 'Show video controls',
      onTap: onTap,
      child: GestureDetector(
        excludeFromSemantics: true,
        key: const ValueKey('message-media-video-viewer-gesture'),
        behavior: HitTestBehavior.opaque,
        onTap: onTap,
        onDoubleTap: transformed.value
            ? () {
                onInteractionEnd();
                resetToFit(cancelMomentum: true);
              }
            : null,
        child: KeyedSubtree(
          key: ValueKey(gestureGeneration.value),
          child: InteractiveViewer(
            key: const ValueKey('message-media-video-viewer-zoom'),
            transformationController: transform,
            minScale: 1,
            maxScale: 4,
            panEnabled: transformed.value,
            boundaryMargin: const EdgeInsets.all(Grid.xxl),
            clipBehavior: Clip.none,
            onInteractionStart: (details) {
              displacement.value = Offset.zero;
              resetRequest.value++;
              reset.stop();
              onInteractionStart();
              dismissGesture.value =
                  details.pointerCount == 1 && !transformed.value;
              if (dismissGesture.value) onDismissStart();
            },
            onInteractionUpdate: (details) {
              if (details.pointerCount > 1 || details.scale != 1) {
                if (dismissGesture.value) onDismissCancel();
                dismissGesture.value = false;
              } else if (dismissGesture.value && !transformed.value) {
                displacement.value += details.focalPointDelta;
                if (onSwipe == null ||
                    displacement.value.dy.abs() >=
                        displacement.value.dx.abs()) {
                  onDismissUpdate(details.focalPointDelta.dy);
                }
              }
            },
            onInteractionEnd: (details) {
              onInteractionEnd();
              if (dismissGesture.value) {
                dismissGesture.value = false;
                final delta = displacement.value;
                if (onSwipe != null && delta.dx.abs() > delta.dy.abs()) {
                  onDismissCancel();
                  if (delta.dx.abs() >= 40 ||
                      details.velocity.pixelsPerSecond.dx.abs() >= 500) {
                    onSwipe!(delta.dx.isNegative ? 1 : -1);
                  }
                } else {
                  onDismissEnd(details.velocity.pixelsPerSecond.dy);
                }
              } else if (transform.value.getMaxScaleOnAxis() <= 1.001) {
                // Finish a pinch back to fit at the original centered position,
                // so the next downward swipe can dismiss rather than pan.
                resetToFit();
              }
            },
            child: child,
          ),
        ),
      ),
    );
  }
}
