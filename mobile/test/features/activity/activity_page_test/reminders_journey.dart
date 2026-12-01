part of '../activity_page_test.dart';

void _reminderJourney(
  Future<Widget> Function({
    List<Reminder> reminders,
    List<Override> overrides,
    TextScaler? textScaler,
    EdgeInsets mediaPadding,
  })
  buildTestable,
  int now,
) {
  testWidgets(
    'reads standalone notes, opens linked messages, and reschedules '
    'an existing reminder',
    (tester) async {
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(390, 844);
      addTearDown(tester.view.reset);
      Future<void> chooseType(String label) async {
        if (defaultTargetPlatform == TargetPlatform.iOS) {
          tester
              .widget<IosMessageCreateButton>(
                find.byKey(const ValueKey('activity-type-menu')),
              )
              .actions
              .singleWhere((action) => action.label == label)
              .onPressed!();
          await tester.pumpAndSettle();
        } else {
          await tester.tap(find.byKey(const ValueKey('activity-type-menu')));
          await tester.pumpAndSettle();
          await tester.tap(
            find.ancestor(
              of: find.descendant(
                of: find.byKey(const ValueKey('activity-type-popover')),
                matching: find.text(label),
              ),
              matching: find.byWidgetPredicate((w) => w is PopupMenuItem),
            ),
          );
          await tester.pumpAndSettle();
        }
      }

      const directory = String.fromEnvironment('REMINDER_CAPTURE_DIR');
      final captureWidgets =
          directory.isNotEmpty &&
          defaultTargetPlatform == TargetPlatform.android;
      if (captureWidgets) {
        await tester.runAsync(() async {
          for (final font in {
            'Inter': 'assets/fonts/InterVariable.ttf',
            'BuzzTabler': 'assets/fonts/TablerIcons.ttf',
          }.entries) {
            await (FontLoader(
              font.key,
            )..addFont(rootBundle.load(font.value))).load();
          }
        });
      }
      final capture = GlobalKey();
      Future<void> captureState(String name) async {
        if (!captureWidgets) return;
        await tester.runAsync(() async {
          final boundary =
              capture.currentContext!.findRenderObject()!
                  as RenderRepaintBoundary;
          final image = await boundary.toImage(pixelRatio: 2);
          final data = await image.toByteData(format: ui.ImageByteFormat.png);
          await Directory(directory).create(recursive: true);
          await File(
            '$directory/${defaultTargetPlatform.name}-$name.png',
          ).writeAsBytes(data!.buffer.asUint8List());
          image.dispose();
        });
      }

      final reminders = _CapturingReminderService();
      final existing = Reminder(
        id: 'reminder-d1',
        notBefore: now + 600,
        status: 'pending',
        target: const ReminderTarget(
          eventId: 'm1',
          channelId: 'ch1',
          preview: 'Hey check this out',
          authorPubkey:
              'a11ce00000000000000000000000000000000000000000000000000000000000',
        ),
        note: 'Reply after standup',
        createdAt: now - 60,
        eventId: 'reminder-event-1',
      );
      final note = [
        'Prepare for the planning meeting',
        for (var i = 1; i <= 24; i++)
          '$i. Review the open questions and bring the latest project notes. '
              'Keep the decisions and next steps together.',
        'Final step: send the agreed plan to the team.',
      ].join('\n\n');
      final standalone = Reminder(
        id: 'standalone',
        notBefore: now - 60,
        status: 'pending',
        target: null,
        note: note,
        createdAt: now - 120,
        eventId: 'standalone-event',
      );
      await tester.pumpWidget(
        RepaintBoundary(
          key: capture,
          child: await buildTestable(
            reminders: [standalone, existing],
            textScaler: const TextScaler.linear(1.5),
            mediaPadding: const EdgeInsets.only(top: 44, bottom: 34),
            overrides: [
              reminder.reminderServiceProvider.overrideWithValue(reminders),
            ],
          ),
        ),
      );
      await tester.pumpAndSettle();
      await chooseType('Reminders');
      final noteRow = find.byKey(const ValueKey('reminder-row-standalone'));
      final preview = tester.widget<Text>(
        find.descendant(of: noteRow, matching: find.text(note)),
      );
      expect(preview.maxLines, 2);
      expect(preview.overflow, TextOverflow.ellipsis);
      await captureState('preview');
      await tester.tap(noteRow);
      await tester.pumpAndSettle();

      expect(find.text('Reminder has no linked message'), findsNothing);
      expect(find.byType(ChannelDetailPage), findsNothing);
      final reader = find.byType(SelectableText);
      expect(reader, findsOneWidget);
      expect(tester.widget<SelectableText>(reader).data, note);
      final scrollView = find.ancestor(
        of: reader,
        matching: find.byType(SingleChildScrollView),
      );
      final scrollable = tester.state<ScrollableState>(
        find
            .descendant(of: scrollView, matching: find.byType(Scrollable))
            .first,
      );
      expect(scrollable.position.maxScrollExtent, greaterThan(0));
      await captureState('reader-top');
      await tester.drag(scrollView, const Offset(0, -300));
      await tester.pumpAndSettle();
      expect(scrollable.position.pixels, greaterThan(0));
      scrollable.position.jumpTo(scrollable.position.maxScrollExtent);
      await tester.pumpAndSettle();
      final editable = tester.state<EditableTextState>(
        find.byType(EditableText),
      );
      final caret = editable.renderEditable.getLocalRectForCaret(
        TextPosition(offset: note.length),
      );
      final lastLine = editable.renderEditable.localToGlobal(caret.center);
      expect(tester.getRect(scrollView).contains(lastLine), isTrue);
      expect(lastLine.dy, lessThan(844 - 34));
      await captureState('reader-end');
      await tester.longPressAt(lastLine - const Offset(20, 0));
      await tester.pumpAndSettle();
      expect(editable.textEditingValue.selection.isCollapsed, isFalse);
      await captureState('reader-selection');
      expect(find.byTooltip('Close sheet'), findsOneWidget);
      if (defaultTargetPlatform == TargetPlatform.iOS) {
        tester
            .widget<IosGlassNavigationButton>(
              find.byKey(const ValueKey('buzz-sheet-ios-glass-close')),
            )
            .onPressed!();
      } else {
        await tester.tap(find.byTooltip('Close sheet'));
      }
      await tester.pumpAndSettle();
      expect(reader, findsNothing);
      expect(noteRow, findsOneWidget);
      expect(reminders.saved, isEmpty);

      await tester.tap(find.byKey(const ValueKey('reminder-row-reminder-d1')));
      await tester.pumpAndSettle();
      final page = tester.widget<ChannelDetailPage>(
        find.byType(ChannelDetailPage),
      );
      expect(page.channel.id, 'ch1');
      expect(page.initialMessageId, 'm1');
      expect(find.byType(BottomSheet), findsNothing);
      Navigator.of(tester.element(find.byType(ChannelDetailPage))).pop();
      await tester.pumpAndSettle();
      await chooseType('All');

      await tester.longPress(find.byKey(const ValueKey('inbox-row-m1')));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Remind me'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('In 1 hour'));
      await tester.pumpAndSettle();

      final saved = reminders.saved.single;
      expect(saved.dTag, 'reminder-d1');
      expect(saved.note, 'Reply after standup');
      expect(find.text('Reminder updated'), findsOneWidget);
      expect(tester.takeException(), isNull);
      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pumpAndSettle();
    },
    variant: TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
  );
}
