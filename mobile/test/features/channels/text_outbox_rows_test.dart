import 'dart:io';

import 'package:buzz/features/channels/text_outbox_provider.dart';
import 'package:buzz/features/channels/text_outbox_rows.dart';
import 'package:buzz/shared/outbox/text_outbox_store.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

const _scope = (communityId: 'community', pubkey: 'author');

TextOutboxDraft _draft(String text) => (
  channelId: 'channel',
  parentId: null,
  rootId: null,
  text: text,
  content: text,
  recipients: const [],
  tags: const [],
  personal: false,
  implicitSoloAgent: null,
);

Widget _rows(Object saved, {double bottomInset = 0, double textScale = 1}) =>
    ProviderScope(
      overrides: [
        textOutboxMessagesProvider(_scope).overrideWith(
          (ref) async => saved is List<TextOutboxMessage>
              ? saved
              : throw StateError('$saved'),
        ),
      ],
      child: MaterialApp(
        theme: AppTheme.light(),
        home: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(
              viewPadding: EdgeInsets.only(bottom: bottomInset),
              textScaler: TextScaler.linear(textScale),
            ),
            child: const Scaffold(
              body: Align(
                alignment: Alignment.bottomCenter,
                child: TextOutboxRows(
                  scope: _scope,
                  channelId: 'channel',
                  visibleEventIds: [],
                  atBottom: true,
                ),
              ),
            ),
          ),
        ),
      ),
    );

void main() {
  late Directory directory;
  late TextOutboxStore store;
  late List<TextOutboxMessage> saved;

  setUp(() async {
    directory = await Directory.systemTemp.createTemp('text-outbox-rows');
    store = TextOutboxStore(directory: () async => directory);
    for (final (id, text) in [
      ('one', 'first saved text\nwith more lines\nthat wrap\nand wrap'),
      ('two', 'second saved text'),
    ]) {
      await store.enqueue(_scope, id, _draft(text));
      await store.setStatus(_scope, id, TextOutboxStatus.failed);
    }
    // The relay couldn't take it and a read missed it: maybe deleted.
    await store.markUnconfirmed(_scope, 'two');
    saved = await store.list(_scope);
  });

  tearDown(() async {
    store.close();
    await directory.delete(recursive: true);
  });

  testWidgets('saved sends sit on a surface with named, reachable actions', (
    tester,
  ) async {
    final semantics = tester.ensureSemantics();
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final copied = <Object?>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') copied.add(call.arguments);
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    await tester.pumpWidget(_rows(saved, bottomInset: 34, textScale: 1.5));
    await tester.pumpAndSettle();

    // The timeline scrolls beneath the dock, so the rows paint a surface.
    final surface = tester.widget<DecoratedBox>(
      find
          .ancestor(
            of: find.bySemanticsLabel('Saved sends'),
            matching: find.byType(DecoratedBox),
          )
          .first,
    );
    expect(
      (surface.decoration as BoxDecoration).color,
      AppTheme.light().colorScheme.surface,
    );

    // Repeated actions say which text they act on.
    expect(find.bySemanticsLabel('Retry: first saved text'), findsOneWidget);
    expect(find.bySemanticsLabel('Discard: first saved text'), findsOneWidget);

    // The list is its own scroll view, inset above the system bar.
    final list = tester.widget<ListView>(find.byType(ListView));
    expect(list.primary, isFalse);
    expect(list.padding?.resolve(TextDirection.ltr).bottom, 34);

    // Large text still shows a whole four-line row with its recovery buttons.
    expect(
      tester.getRect(find.text('Discard').first).bottom,
      lessThanOrEqualTo(tester.getRect(find.byType(ListView)).bottom - 34),
    );

    await tester.tap(find.text('Copy text').first);
    await tester.pump();
    expect(copied, [
      {'text': 'first saved text\nwith more lines\nthat wrap\nand wrap'},
    ]);
    expect(find.text('Copied'), findsOneWidget);
    await tester.drag(find.byType(ListView), const Offset(0, -400));
    await tester.pump();
    // A send that may have been deleted says so before it is sent again.
    expect(
      find.text('Possibly sent. Check the chat before sending again.'),
      findsOneWidget,
    );
    expect(
      find.bySemanticsLabel('Send again: second saved text'),
      findsOneWidget,
    );
    await tester.pumpAndSettle(const Duration(seconds: 5));
    semantics.dispose();
  });

  testWidgets('a failure to open saved sends is announced', (tester) async {
    final semantics = tester.ensureSemantics();
    await tester.pumpWidget(_rows('unreadable'));
    await tester.pumpAndSettle();

    expect(
      tester.getSemantics(find.text('Couldn’t open saved sends.')),
      matchesSemantics(label: 'Couldn’t open saved sends.', isLiveRegion: true),
    );
    semantics.dispose();
  });
}
