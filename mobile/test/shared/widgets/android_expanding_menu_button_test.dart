import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/widgets/android_expanding_menu_button.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

Widget _app({required bool reducedMotion}) => MaterialApp(
  theme: AppTheme.light(),
  builder: (context, child) => MediaQuery(
    data: MediaQuery.of(context).copyWith(disableAnimations: reducedMotion),
    child: child!,
  ),
  home: MenuSnapshotBoundary(
    child: Scaffold(
      body: Center(
        child: AndroidExpandingMenuButton(
          blurBackground: true,
          actions: [(label: 'New channel', symbol: 'plus', onPressed: () {})],
        ),
      ),
    ),
  ),
);

RawImage? _snapshot(WidgetTester tester) => tester
    .widgetList<RawImage>(find.byType(RawImage))
    .where((image) => image.image != null)
    .firstOrNull;

void main() {
  for (final reducedMotion in [false, true]) {
    testWidgets('New hands off to its blurred menu without a blank frame '
        '(reduced motion: $reducedMotion)', (tester) async {
      await tester.pumpWidget(_app(reducedMotion: reducedMotion));
      await tester.tap(find.text('New'));
      await tester.pump();

      // The frame that hides New must already contain the menu.
      expect(find.text('New channel'), findsOneWidget);

      await tester.pumpAndSettle();
      expect(_snapshot(tester), isNotNull);

      await tester.tapAt(const Offset(4, 4));
      await tester.pumpAndSettle();
      expect(find.text('New channel'), findsNothing);
      expect(_snapshot(tester), isNull);
    });
  }
}
