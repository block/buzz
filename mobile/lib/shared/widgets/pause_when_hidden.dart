import 'package:flutter/widgets.dart';

/// Pauses tickers and animated images below it while an [IndexedStack] hides
/// it, such as the tab that isn't showing.
///
/// Wrap leaves only: a [TickerMode] change rebuilds every Riverpod consumer
/// below it. A leaf that runs its own ticker can read [Visibility.of]
/// directly instead.
class PauseWhenHidden extends StatelessWidget {
  const PauseWhenHidden({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) =>
      TickerMode(enabled: Visibility.of(context), child: child);
}
