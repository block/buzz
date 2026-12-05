import 'dart:math' as math;

import 'package:flutter/material.dart';
import 'package:flutter_hooks/flutter_hooks.dart';

import '../../../shared/widgets/step_clock.dart';

/// Desktop's three quiet opacity pulses. The containing row owns semantics.
///
/// Every visible row steps from one shared [StepClock] at about 12 fps
/// instead of animating at display rate, which also keeps rows in phase.
class SoloWorkingDots extends HookWidget {
  const SoloWorkingDots({super.key, required this.color});

  final Color color;

  @override
  Widget build(BuildContext context) {
    final reducedMotion = MediaQuery.disableAnimationsOf(context);
    // Visibility.of also stops rows in a hidden IndexedStack tab, such as
    // Messages while Home is showing, without a tab-wide TickerMode.
    final animate =
        TickerMode.valuesOf(context).enabled &&
        Visibility.of(context) &&
        !reducedMotion;
    // A per-row revision, not the shared step: a row that rejoins while
    // another row kept the clock running must still rebuild on its next tick.
    final revision = useState(0);
    useEffect(() {
      if (!animate) return null;
      void onStep() => revision.value++;
      _clock.add(onStep);
      return () => _clock.remove(onStep);
    }, [animate]);
    final phase = _clock.phase;
    return ExcludeSemantics(
      child: RepaintBoundary(
        child: SizedBox(
          height: 20,
          child: Row(
            mainAxisSize: MainAxisSize.min,
            children: [
              for (var index = 0; index < 3; index++) ...[
                if (index > 0) const SizedBox(width: 2),
                Opacity(
                  opacity: reducedMotion
                      ? 1
                      : 0.35 +
                            0.65 *
                                (1 -
                                    math.cos(
                                      2 * math.pi * (phase - index / 7),
                                    )) /
                                2,
                  child: DecoratedBox(
                    decoration: BoxDecoration(
                      color: color,
                      shape: BoxShape.circle,
                    ),
                    child: const SizedBox.square(dimension: 4),
                  ),
                ),
              ],
            ],
          ),
        ),
      ),
    );
  }
}

/// The 1400 ms pulse in 17 steps, about 12 fps.
final _clock = StepClock(
  cycle: const Duration(milliseconds: 1400),
  stepsPerCycle: 17,
);

/// Whether the shared pulse timer exists, for tests.
@visibleForTesting
bool get debugSoloWorkingDotsClockRunning => _clock.running;
