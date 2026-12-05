import 'dart:async';

import 'package:buzz/features/activity/activity_page.dart';
import 'package:buzz/features/activity/inbox_unread_provider.dart';
import 'package:buzz/features/agents/agents_page.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/unread_badge/observed_unread_event.dart';
import 'package:buzz/features/channels/me/me_section.dart';
import 'package:buzz/features/home/home_page.dart';
import 'package:buzz/features/home/messages_navigation_bar.dart';
import 'package:buzz/features/search/search_page.dart';
import 'package:buzz/shared/me/default_agent.dart';
import 'package:buzz/shared/read_state/read_state_provider.dart';
import 'package:buzz/shared/relay/app_lifecycle_provider.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/widgets/adaptive_conversation_pane.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:hooks_riverpod/misc.dart';
import 'package:shared_preferences/shared_preferences.dart';

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  setUp(() {
    binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform_views,
      (_) async => null,
    );
  });
  tearDown(() {
    binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform_views,
      null,
    );
  });

  Future<Widget> buildHome({
    _Channels Function() channels = _Channels.new,
    List<Override> overrides = const [],
  }) async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    return ProviderScope(
      overrides: [
        savedPrefsProvider.overrideWithValue(prefs),
        inboxHasUnreadProvider.overrideWithValue(false),
        defaultAgentProvider.overrideWith((ref) => Stream.value(null)),
        channelsProvider.overrideWith(channels),
        appLifecycleProvider.overrideWith(_Lifecycle.new),
        ...overrides,
      ],
      child: MaterialApp(
        theme: AppTheme.light(),
        builder: (context, child) => MediaQuery(
          data: MediaQuery.of(context).copyWith(disableAnimations: true),
          child: child!,
        ),
        home: HomePage(
          onAgents: showAgents,
          openBestieConversation: (_, _, _) async {},
          mePageBuilder: (_, _, _) => const SliverToBoxAdapter(
            child: MeSection(label: 'Chats', children: [Text('Personal')]),
          ),
          settingsPageBuilder: (_) =>
              const Scaffold(body: Text('Settings destination')),
        ),
      ),
    );
  }

  testWidgets(
    'a tablet keyboard drives Home with desktop keys',
    variant: const TargetPlatformVariant({
      TargetPlatform.android,
      TargetPlatform.iOS,
    }),
    (tester) async {
      final platform = defaultTargetPlatform;
      tester.view.devicePixelRatio = 1;
      // An 11-inch iPad in landscape: the sidebar and conversation side by
      // side.
      tester.view.physicalSize = const Size(1194, 834);
      addTearDown(tester.view.reset);
      await tester.pumpWidget(await buildHome());
      await tester.pumpAndSettle();
      final mod = platform == TargetPlatform.iOS
          ? LogicalKeyboardKey.metaLeft
          : LogicalKeyboardKey.controlLeft;
      Future<void> chord(
        LogicalKeyboardKey key, {
        List<LogicalKeyboardKey> modifiers = const [],
      }) async {
        for (final modifier in modifiers) {
          await tester.sendKeyDownEvent(modifier);
        }
        await tester.sendKeyEvent(key);
        for (final modifier in modifiers.reversed) {
          await tester.sendKeyUpEvent(modifier);
        }
        await tester.pumpAndSettle();
      }

      tester
          .widget<MessagesNavigationBar>(find.byType(MessagesNavigationBar))
          .selectTab(MobileTab.messages);
      await tester.pumpAndSettle();
      final pane = ConversationPaneScope.maybeOf(
        tester.element(find.text('Personal')),
      )!;

      // Option+Down walks the sidebar's rows and wraps; Option+Up goes back.
      final visited = <String?>[];
      for (var i = 0; i < 3; i++) {
        await chord(
          LogicalKeyboardKey.arrowDown,
          modifiers: [LogicalKeyboardKey.altLeft],
        );
        visited.add(pane.selectedId);
      }
      expect(visited.toSet(), {'general', 'random'});
      expect(visited[2], visited[0]);
      expect(find.byType(ChannelDetailPage), findsOneWidget);
      // Side by side, Home's navigation stays under the sidebar instead of
      // covering the conversation's composer.
      expect(
        tester.getRect(find.byType(MessagesNavigationBar)).right,
        lessThanOrEqualTo(tester.getRect(find.byType(ChannelDetailPage)).left),
      );
      await chord(
        LogicalKeyboardKey.arrowUp,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      expect(pane.selectedId, visited[1]);
      // Nothing is unread, so the unread chord leaves the selection alone.
      await chord(
        LogicalKeyboardKey.arrowDown,
        modifiers: [LogicalKeyboardKey.altLeft, LogicalKeyboardKey.shiftLeft],
      );
      expect(pane.selectedId, visited[1]);
      // As on desktop, holding the chord steps once: repeats open nothing.
      await tester.sendKeyDownEvent(LogicalKeyboardKey.altLeft);
      await tester.sendKeyDownEvent(LogicalKeyboardKey.arrowDown);
      await tester.pumpAndSettle();
      final held = pane.selectedId;
      expect(held, isNot(visited[1]));
      for (var i = 0; i < 3; i++) {
        await tester.sendKeyRepeatEvent(LogicalKeyboardKey.arrowDown);
        await tester.pumpAndSettle();
      }
      await tester.sendKeyUpEvent(LogicalKeyboardKey.arrowDown);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.altLeft);
      await tester.pumpAndSettle();
      expect(pane.selectedId, held);
      await chord(
        LogicalKeyboardKey.arrowUp,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      expect(pane.selectedId, visited[1]);

      // Under a thread page, keys that would replace the conversation wait,
      // and the rest still work.
      unawaited(
        Navigator.of(tester.element(find.byType(ChannelDetailPage))).push(
          MaterialPageRoute<void>(
            builder: (_) => const Scaffold(body: Text('Thread page')),
          ),
        ),
      );
      await tester.pumpAndSettle();
      await chord(
        LogicalKeyboardKey.arrowDown,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      await chord(LogicalKeyboardKey.digit1, modifiers: [mod]);
      expect(pane.selectedId, visited[1]);
      expect(find.text('Thread page'), findsOneWidget);
      await chord(LogicalKeyboardKey.keyK, modifiers: [mod]);
      expect(find.byType(SearchPage), findsOneWidget);
      await chord(LogicalKeyboardKey.bracketLeft, modifiers: [mod]);
      expect(find.byType(SearchPage), findsNothing);
      Navigator.of(tester.element(find.text('Thread page'))).pop();
      await tester.pumpAndSettle();

      // A sheet over the conversation, such as Edit message, keeps the keys:
      // stepping away would discard what it holds.
      unawaited(
        showModalBottomSheet<void>(
          context: tester.element(find.byType(ChannelDetailPage)),
          builder: (_) => const TextField(key: ValueKey('sheet-field')),
        ),
      );
      await tester.pumpAndSettle();
      await chord(
        LogicalKeyboardKey.arrowDown,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      await chord(LogicalKeyboardKey.digit1, modifiers: [mod]);
      expect(pane.selectedId, visited[1]);
      expect(find.byKey(const ValueKey('sheet-field')), findsOneWidget);
      Navigator.of(
        tester.element(find.byKey(const ValueKey('sheet-field'))),
      ).pop();
      await tester.pumpAndSettle();

      // Mod+L puts the caret in the open conversation's composer.
      expect(
        FocusManager.instance.primaryFocus?.context
            ?.findAncestorWidgetOfExactType<EditableText>(),
        isNull,
      );
      await chord(LogicalKeyboardKey.keyL, modifiers: [mod]);
      final focused = FocusManager.instance.primaryFocus!.context!;
      expect(focused.findAncestorWidgetOfExactType<EditableText>(), isNotNull);
      expect(
        focused.findAncestorWidgetOfExactType<ChannelDetailPage>(),
        isNotNull,
      );
      FocusManager.instance.primaryFocus!.unfocus();
      await tester.pumpAndSettle();

      // Mod+K opens Search over Home, and Mod+[ leaves it.
      await chord(LogicalKeyboardKey.keyK, modifiers: [mod]);
      expect(find.byType(SearchPage), findsOneWidget);
      // Home's own keys wait while Search covers it.
      await chord(
        LogicalKeyboardKey.arrowDown,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      expect(pane.selectedId, visited[1]);
      await chord(LogicalKeyboardKey.bracketLeft, modifiers: [mod]);
      expect(find.byType(SearchPage), findsNothing);

      await chord(
        LogicalKeyboardKey.keyA,
        modifiers: [mod, LogicalKeyboardKey.shiftLeft],
      );
      expect(find.byType(ActivityPage), findsOneWidget);
      await chord(LogicalKeyboardKey.bracketLeft, modifiers: [mod]);
      expect(find.byType(ActivityPage), findsNothing);

      await chord(LogicalKeyboardKey.comma, modifiers: [mod]);
      expect(find.text('Settings destination'), findsOneWidget);
      await chord(LogicalKeyboardKey.bracketLeft, modifiers: [mod]);
      expect(find.text('Settings destination'), findsNothing);

      // The other modifier does nothing: Ctrl+K on an iPad, Cmd+K elsewhere.
      await chord(
        LogicalKeyboardKey.keyK,
        modifiers: [
          platform == TargetPlatform.iOS
              ? LogicalKeyboardKey.controlLeft
              : LogicalKeyboardKey.metaLeft,
        ],
      );
      expect(find.byType(SearchPage), findsNothing);

      // Mod+/ lists every shortcut with its keys for this platform.
      await chord(LogicalKeyboardKey.slash, modifiers: [mod]);
      expect(
        find.byKey(const ValueKey('keyboard-shortcuts-help')),
        findsOneWidget,
      );
      expect(find.text('Search'), findsWidgets);
      expect(
        find.text(platform == TargetPlatform.iOS ? '⌘K' : 'Ctrl+K'),
        findsOneWidget,
      );
      expect(
        find.text(platform == TargetPlatform.iOS ? '⌥↓' : 'Alt+↓'),
        findsOneWidget,
      );
      expect(
        find.text(platform == TargetPlatform.iOS ? 'Return' : 'Enter'),
        findsOneWidget,
      );
      await chord(LogicalKeyboardKey.bracketLeft, modifiers: [mod]);
      expect(
        find.byKey(const ValueKey('keyboard-shortcuts-help')),
        findsNothing,
      );

      // At phone width the keyboard keeps its own keys: Option+Arrow moves
      // the caret, and Mod+K opens nothing.
      tester.view.physicalSize = const Size(390, 844);
      await tester.pumpAndSettle();
      await chord(
        LogicalKeyboardKey.arrowDown,
        modifiers: [LogicalKeyboardKey.altLeft],
      );
      expect(pane.selectedId, visited[1]);
      await chord(LogicalKeyboardKey.keyK, modifiers: [mod]);
      expect(find.byType(SearchPage), findsNothing);
    },
  );

  testWidgets('unread stepping skips a row the sidebar shows as read', (
    tester,
  ) async {
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(1194, 834);
    addTearDown(tester.view.reset);
    ObservedUnreadEvent post(String id) => makeObservedUnreadEvent(
      id: id,
      createdAt: 27,
      rootId: null,
      highPriority: false,
      channelType: 'stream',
      isThreadedReply: false,
    );
    await tester.pumpWidget(
      await buildHome(
        channels: () =>
            _Channels(observed: {'general': post('g'), 'random': post('r')}),
        overrides: [
          readStateProvider.overrideWith(
            () => _ReadState(
              const ReadStateState(
                isReady: true,
                pubkey: 'pk',
                // Another device saw General's post: no dot, not bold.
                contexts: {
                  'general': 10,
                  'activity:general': 25,
                  'seen:general': 28,
                  'random': 10,
                },
                version: 0,
              ),
            ),
          ),
        ],
      ),
    );
    await tester.pumpAndSettle();
    tester
        .widget<MessagesNavigationBar>(find.byType(MessagesNavigationBar))
        .selectTab(MobileTab.messages);
    await tester.pumpAndSettle();
    final pane = ConversationPaneScope.maybeOf(
      tester.element(find.text('Personal')),
    )!;
    for (var i = 0; i < 2; i++) {
      await tester.sendKeyDownEvent(LogicalKeyboardKey.altLeft);
      await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.altLeft);
      await tester.pumpAndSettle();
      expect(pane.selectedId, 'random');
    }
  });
}

Channel _channel(String id, String name) => Channel(
  id: id,
  name: name,
  description: '',
  createdBy: 'owner',
  createdAt: DateTime(2026),
  memberCount: 1,
  visibility: 'open',
  channelType: 'stream',
  isMember: true,
);

class _Channels extends ChannelsNotifier {
  _Channels({this.observed = const {}});

  final Map<String, ObservedUnreadEvent> observed;

  @override
  Future<List<Channel>> build() async => [
    _channel('general', 'General'),
    _channel('random', 'Random'),
  ];

  @override
  Map<String, int> get latestObservedByChannel => {
    for (final MapEntry(:key, :value) in observed.entries) key: value.createdAt,
  };

  @override
  Map<String, Map<String, ObservedUnreadEvent>>
  get observedUnreadEventsByChannel => {
    for (final MapEntry(:key, :value) in observed.entries)
      key: {value.id: value},
  };
}

class _ReadState extends ReadStateNotifier {
  _ReadState(this._initial);

  final ReadStateState _initial;

  @override
  ReadStateState build() => _initial;

  @override
  void seedContextsRead(Map<String, int> contexts) {
    for (final MapEntry(:key, :value) in contexts.entries) {
      state = state.copyWithContext(key, value);
    }
  }

  @override
  void markContextRead(
    String contextId,
    int unixTimestamp, {
    bool clearForcedMessages = false,
    bool explicit = false,
  }) => state = state.copyWithContext(contextId, unixTimestamp);
}

class _Lifecycle extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;
}
