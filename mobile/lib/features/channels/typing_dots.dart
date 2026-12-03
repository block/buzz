import 'package:flutter/material.dart';
import 'package:flutter_hooks/flutter_hooks.dart';
import '../../shared/theme/theme.dart';
import '../../shared/widgets/step_clock.dart';

/// Three staggered dots using the desktop typing bounce.
///
/// Every visible set steps from one shared [StepClock] at 20 fps instead of
/// animating at display rate, and doesn't rebuild while all three dots rest.
class TypingDots extends HookWidget {
  const TypingDots({super.key, this.dotSize = 7});

  final double dotSize;

  @override
  Widget build(BuildContext context) {
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    final animate = TickerMode.valuesOf(context).enabled && !reducedMotion;
    // Resting steps share one value, so the state only notifies when the
    // drawn frame changes.
    final frame = useState(0);
    useEffect(() {
      if (!animate) return null;
      // Bounce from the first step whenever the dots start animating.
      final origin = _clock.step;
      void onStep() => frame.value = _frameFor(
        (_clock.step - origin) % _clock.stepsPerCycle,
      );
      _clock.add(onStep);
      onStep();
      return () => _clock.remove(onStep);
    }, [animate]);
    final phase = frame.value / _clock.stepsPerCycle;
    return RepaintBoundary(
      child: Row(
        mainAxisSize: MainAxisSize.min,
        children: List.generate(3, (index) {
          // Keep all three dots still for Reduce Motion.
          final hop = reducedMotion ? 0.0 : _hop(phase, index);
          return Padding(
            padding: EdgeInsets.only(left: index == 0 ? 0 : Grid.quarter),
            child: Transform.translate(
              key: ValueKey('agent-typing-dot-$index'),
              offset: Offset(0, -2 * hop),
              child: Opacity(
                opacity: reducedMotion ? 1 : 0.4 + 0.6 * hop,
                child: Container(
                  width: dotSize,
                  height: dotSize,
                  decoration: BoxDecoration(
                    color: context.colors.onSurfaceVariant,
                    shape: BoxShape.circle,
                  ),
                ),
              ),
            ),
          );
        }),
      ),
    );
  }
}

/// Desktop: 1.2 s linear cycle, 80 ms stagger, peak at 20%, resting from 40%
/// onward.
double _hop(double phase, int index) {
  final dot = (phase - index * 80 / 1200) % 1;
  if (dot >= 0.4) return 0;
  return dot < 0.2 ? dot / 0.2 : (0.4 - dot) / 0.2;
}

/// The step to draw. Every step where all three dots rest draws the same
/// frame as step 0.
int _frameFor(int step) {
  final phase = step / _clock.stepsPerCycle;
  return [for (var i = 0; i < 3; i++) _hop(phase, i)].every((hop) => hop == 0)
      ? 0
      : step;
}

/// The 1200 ms bounce in 24 steps, 20 fps.
final _clock = StepClock(
  cycle: const Duration(milliseconds: 1200),
  stepsPerCycle: 24,
);

/// Whether the shared typing timer exists, for tests.
@visibleForTesting
bool get debugTypingDotsClockRunning => _clock.running;
