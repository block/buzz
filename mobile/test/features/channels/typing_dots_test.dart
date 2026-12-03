import 'package:buzz/features/channels/typing_dots.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  List<double> offsets(WidgetTester tester, [int set = 0]) => [
    for (var index = 0; index < 3; index++)
      tester
          .widget<Transform>(
            find.descendant(
              of: find.byType(TypingDots).at(set),
              matching: find.byKey(ValueKey('agent-typing-dot-$index')),
            ),
          )
          .transform
          .getTranslation()
          .y,
  ];

  Widget dots({bool ticking = true, int sets = 1}) => MaterialApp(
    theme: AppTheme.light(),
    home: TickerMode(
      enabled: ticking,
      child: Column(
        children: [for (var i = 0; i < sets; i++) const TypingDots()],
      ),
    ),
  );

  testWidgets('sets step together at 20 fps with no frames between', (
    tester,
  ) async {
    await tester.pumpWidget(dots(sets: 2));
    await tester.pumpAndSettle();
    expect(debugTypingDotsClockRunning, isTrue);
    final start = offsets(tester);
    expect(tester.binding.hasScheduledFrame, isFalse);

    // Check before pumping: pump draws any frame scheduled in the interval.
    await tester.binding.delayed(const Duration(milliseconds: 40));
    expect(tester.binding.hasScheduledFrame, isFalse);
    await tester.pump();
    expect(offsets(tester), start);

    await tester.binding.delayed(const Duration(milliseconds: 10));
    expect(tester.binding.hasScheduledFrame, isTrue);
    await tester.pump();
    final next = offsets(tester);
    expect(next, isNot(start));
    expect(offsets(tester, 1), next);
    expect(tester.binding.hasScheduledFrame, isFalse);

    await tester.pumpWidget(const SizedBox());
    expect(debugTypingDotsClockRunning, isFalse);
  });

  testWidgets('draws no frames while all three dots rest', (tester) async {
    await tester.pumpWidget(dots());
    await tester.pumpAndSettle();
    expect(offsets(tester).any((y) => y != 0), isTrue);
    // Step forward until every dot rests, within one cycle, then count frames
    // for the rest of the cycle.
    for (var i = 0; i < 24 && offsets(tester).any((y) => y != 0); i++) {
      await tester.pump(const Duration(milliseconds: 50));
    }
    expect(offsets(tester), [0, 0, 0]);
    var frames = 0;
    for (var i = 0; i < 10; i++) {
      await tester.binding.delayed(const Duration(milliseconds: 50));
      if (tester.binding.hasScheduledFrame) frames++;
      await tester.pump();
      expect(offsets(tester), [0, 0, 0]);
    }
    expect(frames, 0);
    await tester.pumpWidget(const SizedBox());
  });

  testWidgets('the clock stops while TickerMode is off and resumes after', (
    tester,
  ) async {
    await tester.pumpWidget(dots(ticking: false));
    await tester.pumpAndSettle();
    expect(debugTypingDotsClockRunning, isFalse);

    await tester.pumpWidget(dots());
    expect(debugTypingDotsClockRunning, isTrue);
    final start = offsets(tester);
    await tester.pump(const Duration(milliseconds: 150));
    expect(offsets(tester), isNot(start));

    await tester.pumpWidget(dots(ticking: false));
    expect(debugTypingDotsClockRunning, isFalse);
    await tester.pumpWidget(const SizedBox());
  });
}
