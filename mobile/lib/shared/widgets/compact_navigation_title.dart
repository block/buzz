import 'package:flutter/widgets.dart';

/// Switches a floating portrait stack to the native inline title in tight space.
class CompactNavigationTitle extends InheritedWidget {
  const CompactNavigationTitle({
    required this.compact,
    required super.child,
    super.key,
  });

  final bool compact;

  static bool of(BuildContext context) =>
      context
          .dependOnInheritedWidgetOfExactType<CompactNavigationTitle>()
          ?.compact ??
      false;

  @override
  bool updateShouldNotify(CompactNavigationTitle oldWidget) =>
      compact != oldWidget.compact;
}
