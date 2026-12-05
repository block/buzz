part of '../catch_up_page.dart';

class _UpdateHeadline extends HookWidget {
  const _UpdateHeadline({
    super.key,
    required this.text,
    required this.style,
    required this.hasUpdates,
    this.wipe = false,
    required this.count,
  });

  final String text;
  final TextStyle style;
  final bool hasUpdates;
  final bool wipe;
  final int count;

  @override
  Widget build(BuildContext context) {
    final motion = useAnimationController(
      duration: const Duration(milliseconds: 600),
      initialValue: 1,
    );
    final seen = useRef(false);
    final reduced = MediaQuery.disableAnimationsOf(context);
    final route = ModalRoute.of(context);
    final transition = route?.animation;
    final current = route?.isCurrent ?? true;
    useEffect(() {
      void start([AnimationStatus? status]) {
        if (!wipe || !hasUpdates || !current || seen.value) return;
        if (transition != null && !transition.isCompleted) return;
        seen.value = true;
        if (!reduced) motion.forward(from: 0);
      }

      if (wipe && hasUpdates && current && !seen.value && !reduced) {
        motion.value = 0;
      }
      if (reduced || !hasUpdates) motion.value = 1;
      start();
      transition?.addStatusListener(start);
      return () => transition?.removeStatusListener(start);
    }, [hasUpdates, reduced, current, transition]);
    final roll = useAnimationController(
      duration: const Duration(milliseconds: 220),
      initialValue: 1,
    );
    final lastVisible = useRef<int?>(null);
    final from = useRef(count);
    useEffect(() {
      final before = lastVisible.value;
      final watching =
          current && hasUpdates && (transition?.isCompleted ?? true);
      lastVisible.value = watching ? count : null;
      if (watching &&
          !reduced &&
          motion.isCompleted &&
          before != null &&
          before != count) {
        from.value = before;
        roll.forward(from: 0);
      } else {
        roll.value = 1;
      }
      return null;
    }, [count, current, hasUpdates, reduced, transition?.isCompleted]);
    final label = Text(text, style: style);
    return AnimatedBuilder(
      animation: Listenable.merge([motion, roll]),
      builder: (context, _) {
        if (motion.isCompleted && !roll.isCompleted && count > 0) {
          final before = from.value.toString();
          final after = count.toString();
          final width = math.max(before.length, after.length);
          final oldDigits = before.padLeft(width);
          final newDigits = after.padLeft(width);
          final t = Curves.easeOutCubic.transform(roll.value);
          final direction = count > from.value ? 1.0 : -1.0;
          Widget digit(String value, double offset, double alpha) =>
              FractionalTranslation(
                translation: Offset(0, offset),
                child: Opacity(
                  opacity: alpha,
                  child: Text(value.trim(), style: style),
                ),
              );
          return Text.rich(
            TextSpan(
              children: [
                const TextSpan(text: 'You have '),
                WidgetSpan(
                  alignment: PlaceholderAlignment.baseline,
                  baseline: TextBaseline.alphabetic,
                  child: Row(
                    mainAxisSize: MainAxisSize.min,
                    children: [
                      for (var i = 0; i < width; i++)
                        if (oldDigits[i] == newDigits[i])
                          Text(newDigits[i], style: style)
                        else
                          ClipRect(
                            child: Stack(
                              children: [
                                digit(oldDigits[i], -direction * t, 1 - t),
                                digit(newDigits[i], direction * (1 - t), t),
                              ],
                            ),
                          ),
                    ],
                  ),
                ),
                TextSpan(text: count == 1 ? ' update.' : ' updates.'),
              ],
            ),
            style: style,
            semanticsLabel: text,
          );
        }
        if (motion.value == 1) return label;
        return CustomPaint(
          painter: _HeadlineRevealPainter(
            text,
            DefaultTextStyle.of(context).style.merge(style),
            Directionality.of(context),
            MediaQuery.textScalerOf(context),
            motion.value * 600 - 100,
          ),
          child: Opacity(
            opacity: 0,
            alwaysIncludeSemantics: true,
            child: label,
          ),
        );
      },
    );
  }
}

class _HeadlineRevealPainter extends CustomPainter {
  const _HeadlineRevealPainter(
    this.text,
    this.style,
    this.direction,
    this.scaler,
    this.elapsed,
  );
  final String text;
  final TextStyle style;
  final TextDirection direction;
  final TextScaler scaler;
  final double elapsed;

  @override
  void paint(Canvas canvas, Size size) {
    if (elapsed <= 0) return;
    final paragraph = TextPainter(
      text: TextSpan(text: text, style: style),
      textDirection: direction,
      textScaler: scaler,
    )..layout(maxWidth: size.width);
    final letters = text.characters;
    final delay = math.min(16.0, 280 / math.max(1, letters.length - 1));
    var offset = 0;
    for (final (i, letter) in letters.indexed) {
      final start = offset;
      offset += letter.length;
      final progress = ((elapsed - i * delay) / 220).clamp(0.0, 1.0);
      if (progress == 0 || letter.trim().isEmpty) continue;
      final eased = Curves.easeOut.transform(progress);
      final blur = 3 * (1 - eased);
      for (final box in paragraph.getBoxesForSelection(
        TextSelection(baseOffset: start, extentOffset: offset),
      )) {
        final rect = box.toRect();
        canvas.save();
        canvas.translate(0, 4 * (1 - eased));
        final paint = Paint()..color = Colors.white.withValues(alpha: eased);
        if (blur > 0) {
          paint.imageFilter = ui.ImageFilter.blur(sigmaX: blur, sigmaY: blur);
        }
        canvas.saveLayer(rect.inflate(10), paint);
        canvas.clipRect(rect);
        paragraph.paint(canvas, Offset.zero);
        canvas.restore();
        canvas.restore();
      }
    }
    paragraph.dispose();
  }

  @override
  bool shouldRepaint(_HeadlineRevealPainter old) =>
      elapsed != old.elapsed ||
      text != old.text ||
      style != old.style ||
      direction != old.direction ||
      scaler != old.scaler;
}

class _ScrollFade extends StatelessWidget {
  const _ScrollFade({required this.offset, required this.child});
  final double offset;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    final progress = (offset / 200).clamp(0.0, 1.0);
    return IgnorePointer(
      ignoring: progress == 1,
      child: Opacity(
        opacity: 1 - progress,
        child: Transform.scale(
          scale: MediaQuery.disableAnimationsOf(context)
              ? 1
              : 1 - .1 * progress,
          alignment: Alignment.topCenter,
          child: child,
        ),
      ),
    );
  }
}

// Keep the greeting in place as cards scroll over it. The shift depends on
// the current layout because live updates can resize both the intro and feed.
class _ScrollingIntro extends SingleChildRenderObjectWidget {
  const _ScrollingIntro({
    required this.scrollOffset,
    required this.availableHeight,
    required super.child,
  });
  final double scrollOffset;
  final double availableHeight;

  @override
  _RenderScrollingIntro createRenderObject(BuildContext context) =>
      _RenderScrollingIntro(scrollOffset, availableHeight);

  @override
  void updateRenderObject(
    BuildContext context,
    _RenderScrollingIntro renderObject,
  ) {
    if (renderObject.scrollOffset == scrollOffset &&
        renderObject.availableHeight == availableHeight) {
      return;
    }
    renderObject.scrollOffset = scrollOffset;
    renderObject.availableHeight = availableHeight;
    renderObject.markNeedsLayout();
  }
}

class _RenderScrollingIntro extends RenderPositionedBox {
  _RenderScrollingIntro(this.scrollOffset, this.availableHeight)
    : super(heightFactor: 1);
  double scrollOffset;
  double availableHeight;

  @override
  void performLayout() {
    super.performLayout();
    final parentData = child!.parentData! as BoxParentData;
    final overflow = math.max(0.0, size.height - availableHeight);
    parentData.offset = Offset(0, math.max(0.0, scrollOffset - overflow));
  }
}

class _LoadingGreeting extends StatelessWidget {
  const _LoadingGreeting({
    required this.style,
    required this.waitingForConnection,
    required this.index,
  });
  final TextStyle style;
  final bool waitingForConnection;
  final int index;
  static const phrases = [
    'Collecting your updates',
    'Checking your mentions',
    'Pulling on threads',
    'Checking your DMs',
  ];
  @override
  Widget build(BuildContext context) {
    final phrase = waitingForConnection
        ? 'Waiting for connection'
        : phrases[index];
    return Stack(
      children: [
        for (final label in [...phrases, 'Waiting for connection'])
          ExcludeSemantics(
            child: Opacity(opacity: 0, child: Text(label, style: style)),
          ),
        _UpdateHeadline(
          key: ValueKey(phrase),
          text: phrase,
          style: style,
          count: 0,
          wipe: true,
          hasUpdates: true,
        ),
      ],
    );
  }
}

class _LoadingTransition extends StatelessWidget {
  const _LoadingTransition({required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    if (MediaQuery.disableAnimationsOf(context)) return child;
    return AnimatedSwitcher(
      duration: _feedRevealDuration,
      switchInCurve: Curves.easeInOutCubic,
      switchOutCurve: Curves.easeInOutCubic,
      layoutBuilder: (current, previous) => Stack(
        alignment: Alignment.topLeft,
        children: [
          for (final outgoing in previous)
            IgnorePointer(child: ExcludeSemantics(child: outgoing)),
          ?current,
        ],
      ),
      transitionBuilder: (child, animation) => FadeTransition(
        opacity: animation,
        child: ScaleTransition(
          alignment: Alignment.topLeft,
          scale: Tween<double>(begin: .9, end: 1).animate(animation),
          child: child,
        ),
      ),
      child: child,
    );
  }
}

const _feedRevealDuration = Duration(milliseconds: 420);

class _FeedEntrance extends StatelessWidget {
  const _FeedEntrance({required super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    if (MediaQuery.disableAnimationsOf(context)) return child;
    return TweenAnimationBuilder<double>(
      tween: Tween(begin: 0, end: 1),
      duration: _feedRevealDuration,
      curve: Curves.easeOutCubic,
      child: child,
      builder: (context, progress, child) => Opacity(
        opacity: progress,
        child: Transform.translate(
          offset: Offset(0, 10 * (1 - progress)),
          child: Transform.scale(scale: .9 + .1 * progress, child: child),
        ),
      ),
    );
  }
}

class _IntroSize extends StatelessWidget {
  const _IntroSize({required this.animate, required this.child});

  final bool animate;
  final Widget child;

  @override
  Widget build(BuildContext context) => animate
      ? AnimatedSize(
          alignment: Alignment.topCenter,
          duration: _feedRevealDuration,
          child: child,
        )
      : child;
}
