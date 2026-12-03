import 'dart:async';

import 'package:flutter/widgets.dart';

/// A looping animation clock that advances in fixed steps on a timer while it
/// has listeners and the app is in the foreground.
///
/// Small looping indicators (working and typing dots) step from one of these
/// instead of animating at display rate. On a phone each frame costs the app,
/// backboardd and the kernel far more than painting the dots does, so the
/// frame rate is the cost. Every widget sharing a clock also steps in the
/// same frames.
class StepClock {
  StepClock({required Duration cycle, required this.stepsPerCycle})
    : _period = Duration(microseconds: cycle.inMicroseconds ~/ stepsPerCycle);

  final int stepsPerCycle;
  final Duration _period;
  final _listeners = <VoidCallback>{};
  int step = 0;
  Timer? _timer;
  AppLifecycleListener? _lifecycle;

  /// Position in the cycle, from 0 up to but excluding 1.
  double get phase => step / stepsPerCycle;

  void add(VoidCallback listener) {
    _listeners.add(listener);
    _sync();
  }

  void remove(VoidCallback listener) {
    _listeners.remove(listener);
    _sync();
  }

  /// Whether the step timer exists.
  bool get running => _timer != null;

  void _sync() {
    if (_listeners.isEmpty) {
      _lifecycle?.dispose();
      _lifecycle = null;
    } else {
      _lifecycle ??= AppLifecycleListener(onStateChange: (_) => _sync());
    }
    final state = WidgetsBinding.instance.lifecycleState;
    final foreground =
        state == null ||
        state == AppLifecycleState.resumed ||
        state == AppLifecycleState.inactive;
    if (_listeners.isNotEmpty && foreground) {
      _timer ??= Timer.periodic(_period, (_) {
        step = (step + 1) % stepsPerCycle;
        for (final listener in List.of(_listeners)) {
          listener();
        }
      });
    } else {
      _timer?.cancel();
      _timer = null;
    }
  }
}
