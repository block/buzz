import 'package:buzz/features/channels/composer_dock_size_reporter.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  testWidgets('iOS reports the settled height of an animated dock', (
    tester,
  ) async {
    final heights = <double>[];
    Widget dock(double height) => Align(
      alignment: Alignment.bottomCenter,
      child: ComposerDockSizeReporter(
        onHeightChanged: heights.add,
        child: AnimatedSize(
          duration: const Duration(milliseconds: 160),
          child: SizedBox(width: 100, height: height),
        ),
      ),
    );
    await tester.pumpWidget(dock(44));
    await tester.pumpWidget(dock(144));
    for (var i = 0; i < 12; i++) {
      await tester.pump(const Duration(milliseconds: 16));
    }
    expect(heights, [44, 144]);
  }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
}
