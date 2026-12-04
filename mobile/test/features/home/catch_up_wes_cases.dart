part of 'catch_up_page_test.dart';

void _wesRegressionTests() {
  FeedItem feedMessage(String id, String text, {bool mention = true}) =>
      FeedItem(
        id: id,
        kind: 9,
        pubkey: author,
        content: text,
        createdAt: 100,
        channelId: 'mobile',
        channelName: 'mobile',
        tags: [
          ['h', 'mobile'],
          if (!mention) ...[
            ['e', root, '', 'reply'],
            ['broadcast', '1'],
          ],
        ],
        category: mention ? 'mention' : 'activity',
      );

  testWidgets(
    'Home folds historical and live edits with the conversation edit authority',
    (tester) async {
      final relay = _ReactionRelay();
      final id = 'c' * 64;
      NostrEvent edit(String signer, int at, String content) => NostrEvent(
        id: 'edit-$at',
        kind: EventKind.streamMessageEdit,
        pubkey: signer,
        createdAt: at,
        tags: [
          ['h', 'mobile'],
          ['e', id],
        ],
        content: content,
        sig: '',
      );
      await _openHome(
        tester,
        inbox: buildInboxItems([feedMessage(id, 'original')]),
        relay: relay,
        history: [edit(author, 101, 'history edit')],
      );
      expect(find.text('history edit'), findsOneWidget);
      expect(find.text('original'), findsNothing);
      relay.deliver('mobile', edit('other', 103, 'unauthorized'));
      await tester.pumpAndSettle();
      expect(find.text('history edit'), findsOneWidget);
      relay.deliver('mobile', edit(author, 102, 'live edit'));
      await tester.pumpAndSettle();
      expect(find.text('live edit'), findsOneWidget);
      expect(find.text('unauthorized'), findsNothing);
    },
  );
  // The newest edit can reach either source first: Home's own history for
  // the message, or the channel cache. Edit seeds from the newest of both.
  for (final newestInChannel in [false, true]) {
    testWidgets('Edit opens the newest revision when it is in the '
        '${newestInChannel ? 'channel cache' : 'Home history'}', (
      tester,
    ) async {
      final id = 'c' * 64;
      final tags = [
        ['h', 'mobile'],
      ];
      final original = NostrEvent(
        id: id,
        kind: 9,
        pubkey: author,
        createdAt: 100,
        tags: tags,
        content: 'original',
        sig: '',
      );
      final edit = NostrEvent(
        id: 'edit',
        kind: EventKind.streamMessageEdit,
        pubkey: author,
        createdAt: 101,
        tags: [
          ...tags,
          ['e', id],
        ],
        content: 'latest revision',
        sig: '',
      );
      await _openHome(
        tester,
        viewer: author,
        inbox: buildInboxItems([feedMessage(id, 'original')]),
        timeline: [original, if (newestInChannel) edit],
        history: [if (!newestInChannel) edit],
      );
      final shown = newestInChannel ? 'original' : 'latest revision';
      await Scrollable.ensureVisible(
        tester.element(find.text(shown)),
        alignment: .5,
      );
      await tester.pumpAndSettle();
      await tester.longPress(find.text(shown));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Edit message'));
      await tester.tap(find.text('Edit message'));
      await tester.pumpAndSettle();
      expect(
        tester
            .widget<EditableText>(find.byType(EditableText).last)
            .controller
            .text,
        'latest revision',
      );
    });
  }
  testWidgets(
    'summary jump reaches the channel after twelve variable-height mentions',
    (tester) async {
      await tester.binding.setSurfaceSize(const Size(390, 844));
      addTearDown(() => tester.binding.setSurfaceSize(null));
      await _openHome(
        tester,
        inbox: buildInboxItems([
          for (var i = 0; i < 12; i++)
            feedMessage(
              'mention-$i',
              List.filled(i % 4 * 5 + 1, 'mention $i').join('\n'),
            ),
        ]),
      );
      await tester.tap(find.text('1 unread channel'));
      await tester.pumpAndSettle();
      expect(find.text('Update in mobile').hitTestable(), findsOneWidget);
    },
  );
  testWidgets('group DM shows the participant cluster and each sender byline', (
    tester,
  ) async {
    await _openHome(tester, includeDm: true, groupDm: true, viewer: root);
    final card = find.byKey(const ValueKey('source:DM'));
    await tester.scrollUntilVisible(
      card,
      250,
      scrollable: find.byType(Scrollable).first,
    );
    expect(
      find.descendant(
        of: card,
        matching: find.byKey(const ValueKey('typing-avatar-cluster')),
      ),
      findsOneWidget,
    );
    expect(
      find.descendant(of: card, matching: find.byType(MessageAuthorMeta)),
      findsNWidgets(2),
    );
  });
  testWidgets('swiping a thread card reads its channel-broadcast reply', (
    tester,
  ) async {
    await _openHome(
      tester,
      inbox: buildInboxItems([
        feedMessage('broadcast', 'broadcast reply', mention: false),
      ]),
    );
    final entry = ProviderScope.containerOf(
      tester.element(find.byType(CatchUpPage)),
      listen: false,
    );
    final thread = entry
        .read(catchUpFeedProvider)
        .singleWhere((e) => e.kind == 'Threads');
    final card = find.byKey(ValueKey(thread.id));
    await tester.scrollUntilVisible(
      card,
      250,
      scrollable: find.byType(Scrollable).first,
    );
    await tester.pumpAndSettle();
    await tester.drag(card, Offset(-tester.getSize(card).width * .8, 0));
    await tester.pumpAndSettle();
    expect(entry.read(readStateProvider).contexts['msg:broadcast'], 100);
    expect(
      entry.read(catchUpFeedProvider).where((e) => e.id == thread.id),
      isEmpty,
    );
  });

  testWidgets(
    'a message exposes its own accessible actions and Reply opens the existing thread',
    (tester) async {
      final pane = ConversationPaneController();
      await _openHome(tester, pane: pane);
      await tester.tap(find.text('1 thread reply'));
      await tester.pumpAndSettle();
      final id = CustomSemanticsAction.getIdentifier(
        const CustomSemanticsAction(label: 'Message actions'),
      );
      final nodes = <SemanticsNode>[];
      void visit(SemanticsNode node) {
        final data = node.getSemanticsData();
        if (data.customSemanticsActionIds?.contains(id) == true) {
          nodes.add(node);
        }
        node.visitChildren((child) {
          visit(child);
          return true;
        });
      }

      visit(
        tester
            .binding
            .renderViews
            .single
            .owner!
            .semanticsOwner!
            .rootSemanticsNode!,
      );
      final message = nodes.singleWhere(
        (n) => n.label.contains('Keep the wide shot.'),
      );
      expect(message.getSemanticsData().flagsCollection.isHeader, isFalse);
      message.owner!.performAction(
        message.id,
        SemanticsAction.customAction,
        id,
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('Reply').hitTestable().last);
      await tester.pumpAndSettle();
      final page =
          pane.detailBuilder!(tester.element(find.byType(CatchUpPage)))
              as ChannelDetailPage;
      expect(page.initialThreadRootId, root);
      expect(page.initialMessageId, 'reply');
      expect(page.focusComposer, isTrue);
    },
  );
}
