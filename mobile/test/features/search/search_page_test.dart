import 'package:buzz/shared/widgets/adaptive_conversation_pane.dart';
import 'package:buzz/shared/widgets/ios_navigation_bar.dart';
import 'package:buzz/shared/widgets/frosted_scaffold.dart';
import 'package:buzz/shared/widgets/frosted_app_bar.dart';
import 'package:buzz/shared/identity_archives/identity_archives.dart';
import 'package:buzz/shared/widgets/buzz_agent_icon.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/compose_bar.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/message_content.dart';
import 'package:buzz/features/channels/small_avatar.dart';
import 'package:buzz/features/profile/profile_provider.dart';
import 'package:buzz/shared/profile/user_cache_provider.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:buzz/features/search/recent_searches_provider.dart';
import 'package:buzz/features/search/search_page.dart';
import 'package:buzz/features/search/search_provider.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/mentions/agent_identity_provider.dart';
import 'package:buzz/shared/me/me_sync.dart';
import 'package:buzz/shared/widgets/concentric_sheet_surface.dart';
import 'package:buzz/shared/widgets/ios_glass_navigation_button.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../../helpers/widget_helpers.dart';

void main() {
  testWidgets('expanded iOS Search keeps its header X below the top edge', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    tester.view.devicePixelRatio = 1;
    tester.view.physicalSize = const Size(951, 669);
    addTearDown(tester.view.reset);
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();
    final close = find.byKey(const Key('search-close'));
    final field = find.byKey(const Key('search-field-container'));
    expect(close, findsOneWidget);
    expect(tester.getRect(close).top, Grid.twelve);
    expect(tester.getRect(field).top, Grid.twelve);
    expect(tester.getRect(close).right, lessThan(tester.getRect(field).left));
    await tester.pumpWidget(const SizedBox());
    debugDefaultTargetPlatformOverride = null;
  });

  testWidgets(
    'Search Close survives result selection without overlapping detail actions',
    (tester) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      tester.view.devicePixelRatio = 1;
      tester.view.physicalSize = const Size(951, 669);
      tester.view.padding = const FakeViewPadding(right: 76);
      tester.view.viewPadding = tester.view.padding;
      addTearDown(tester.view.reset);
      final controller = ConversationPaneController();
      addTearDown(controller.dispose);
      await tester.pumpWidget(
        WidgetHelpers.testable(
          overrides: [
            searchProvider.overrideWith(
              () => _FakeSearchNotifier(const SearchState.initial()),
            ),
            recentSearchesProvider.overrideWith(
              () => _FakeRecentSearchesNotifier(const []),
            ),
            profileProvider.overrideWith(() => _FakeProfileNotifier()),
          ],
          child: Builder(
            builder: (context) => TextButton(
              onPressed: () => Navigator.of(context).push(
                MaterialPageRoute<void>(
                  builder: (_) => AdaptiveConversationDestination(
                    controller: controller,
                    listToolbarSlots: 1,
                    child: const SearchPage(),
                  ),
                ),
              ),
              child: const Text('Open Search'),
            ),
          ),
        ),
      );
      await tester.tap(find.text('Open Search'));
      await tester.pumpAndSettle();
      controller.open(
        'result',
        (_) => FrostedScaffold(
          appBar: FrostedAppBar(
            nativeTitle: 'Result',
            automaticallyImplyLeading: false,
            nativeActions: [
              IosNavigationAction(
                label: 'Result options',
                symbol: 'ellipsis',
                onPressed: () {},
              ),
            ],
          ),
          body: const Text('Selected result'),
        ),
      );
      await tester.pumpAndSettle();
      final close = find.byKey(const ValueKey('duo-toolbar-Close search'));
      final options = find.byKey(const ValueKey('duo-toolbar-Result options'));
      expect(close, findsOneWidget);
      expect(
        tester.getRect(close).bottom,
        lessThanOrEqualTo(tester.getRect(options).top),
      );
      tester
          .widget<IosNavigationBar>(
            find.descendant(of: close, matching: find.byType(IosNavigationBar)),
          )
          .leading!
          .onPressed!();
      await tester.pumpAndSettle();
      expect(find.text('Open Search'), findsOneWidget);
      expect(find.text('Selected result'), findsNothing);
      await tester.pumpWidget(const SizedBox());
      debugDefaultTargetPlatformOverride = null;
    },
  );

  for (final platform in [TargetPlatform.android, TargetPlatform.iOS]) {
    for (final scale in [1.0, 2.0]) {
      testWidgets('search controls stay fixed on $platform at scale $scale', (
        tester,
      ) async {
        debugDefaultTargetPlatformOverride = platform;
        addTearDown(() => debugDefaultTargetPlatformOverride = null);
        tester.view.physicalSize = const Size(390, 844);
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        await tester.pumpWidget(
          WidgetHelpers.testable(
            overrides: [
              searchProvider.overrideWith(
                () => _FakeSearchNotifier(const SearchState.initial()),
              ),
              recentSearchesProvider.overrideWith(
                () => _FakeRecentSearchesNotifier(const []),
              ),
              profileProvider.overrideWith(() => _FakeProfileNotifier()),
            ],
            child: MediaQuery(
              data: MediaQueryData(
                textScaler: TextScaler.linear(scale),
                padding: const EdgeInsets.only(top: 59),
              ),
              child: const SearchPage(),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final field = find.byKey(const Key('search-field-container'));
        final filters = find.byKey(const Key('search-header-filters'));
        final close = find.byKey(const Key('search-close'));
        final fieldRect = tester.getRect(field);
        final filtersRect = tester.getRect(filters);
        expect(
          find.descendant(of: field, matching: find.text('Search')),
          findsOneWidget,
        );
        expect(find.text('Cancel'), findsNothing);
        expect(fieldRect.top, greaterThanOrEqualTo(59));
        expect(tester.getRect(close).right, lessThan(fieldRect.left));
        expect(tester.getSize(close), const Size(48, 48));
        for (final label in ['All', 'Messages', 'Channels', 'People']) {
          expect(
            platform == TargetPlatform.iOS
                ? find.byTooltip(label)
                : find.text(label).hitTestable(),
            findsOneWidget,
          );
        }
        final input = tester.element(find.byType(TextField));
        await tester.tap(find.byType(TextField));
        await tester.pumpAndSettle();
        expect(tester.getRect(field), fieldRect);
        expect(tester.getRect(filters), filtersRect);
        expect(tester.element(find.byType(TextField)), same(input));
        expect(
          tester.widget<TextField>(find.byType(TextField)).focusNode!.hasFocus,
          isTrue,
        );
        await tester.enterText(find.byType(TextField), 'design');
        if (platform == TargetPlatform.iOS) {
          await _pressNativeFilter(tester, 'Channels');
        } else {
          await tester.tap(find.text('Channels'));
        }
        await tester.pumpAndSettle();
        expect(tester.getRect(field), fieldRect);
        expect(tester.getRect(filters), filtersRect);
        expect(
          tester
              .widget<ConcentricSheetSurface>(
                find.byType(ConcentricSheetSurface),
              )
              .usesGlass,
          isTrue,
        );
        expect(
          find.byType(IosGlassNavigationButton),
          platform == TargetPlatform.iOS ? findsNWidgets(5) : findsNothing,
        );
        expect(tester.takeException(), isNull);
        await tester.pumpWidget(const SizedBox.shrink());
        debugDefaultTargetPlatformOverride = null;
      });
    }
  }

  testWidgets('a person result opens their DM without waiting on Solo', (
    tester,
  ) async {
    final dm = Channel(
      id: 'dm-maya',
      name: 'Maya',
      channelType: 'dm',
      visibility: 'private',
      description: '',
      memberCount: 2,
      createdBy: 'test',
      createdAt: DateTime(2025),
      isMember: true,
    );
    final opened = <List<String>>[];
    final waits = <bool>[];
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(
              const SearchState(
                query: 'maya',
                userResults: [
                  DirectoryUser(pubkey: 'maya', displayName: 'Maya'),
                ],
              ),
            ),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
          channelsProvider.overrideWith(() => _FakeChannelsNotifier()),
          channelActionsProvider.overrideWith(
            (ref) => _FakeDmActions(dm, opened, waits),
          ),
          savedPrefsProvider.overrideWithValue(prefs),
          // Solo organization is still loading.
          meGroupsProvider.overrideWith((ref) => const Stream.empty()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const ValueKey('search-person-row-maya')));
    await tester.pump();
    await tester.pump();

    expect(opened, [
      ['maya'],
    ]);
    // The page opens at once instead of waiting on the full channel list.
    expect(waits, [false]);
    final page = tester.widget<ChannelDetailPage>(
      find.byType(ChannelDetailPage),
    );
    expect(page.channel.id, dm.id);
    // The DM is usable at once, not a placement spinner.
    expect(find.byType(ComposeBar), findsOneWidget);
  });

  testWidgets('iOS native filter press selects Channels and filters results', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final state = SearchState(
      query: 'design',
      channelResults: [
        Channel(
          id: 'design',
          name: 'design',
          channelType: 'stream',
          visibility: 'open',
          description: 'Design discussion',
          memberCount: 4,
          createdBy: 'test',
          createdAt: DateTime(2025),
          isMember: true,
        ),
      ],
      userResults: const [DirectoryUser(pubkey: 'maya', displayName: 'Maya')],
    );
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
          channelsProvider.overrideWith(() => _FakeChannelsNotifier()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();
    final channel = find.byKey(const ValueKey('search-channel-row-design'));
    final person = find.byKey(const ValueKey('search-person-row-maya'));
    expect(channel, findsOneWidget);
    expect(person, findsOneWidget);
    expect(
      tester.widget<IosGlassNavigationButton>(_nativeFilter('All')).isSelected,
      isTrue,
    );
    expect(
      tester
          .widget<IosGlassNavigationButton>(_nativeFilter('Channels'))
          .isSelected,
      isFalse,
    );

    await _pressNativeFilter(tester, 'Channels');
    await tester.pumpAndSettle();

    expect(
      tester
          .widget<IosGlassNavigationButton>(_nativeFilter('Channels'))
          .isSelected,
      isTrue,
    );
    expect(
      tester.widget<IosGlassNavigationButton>(_nativeFilter('All')).isSelected,
      isFalse,
    );
    expect(channel, findsOneWidget);
    expect(person, findsNothing);
    expect(tester.takeException(), isNull);
    await tester.pumpWidget(const SizedBox.shrink());
    debugDefaultTargetPlatformOverride = null;
  });

  testWidgets('opening search focuses the field; X dismisses it', (
    tester,
  ) async {
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: Builder(
          builder: (context) => TextButton(
            onPressed: () => Navigator.of(
              context,
            ).push(MaterialPageRoute<void>(builder: (_) => const SearchPage())),
            child: const Text('Open search'),
          ),
        ),
      ),
    );
    await tester.tap(find.text('Open search'));
    await tester.pumpAndSettle();
    final field = tester.widget<TextField>(find.byType(TextField));
    expect(field.focusNode!.hasFocus, isTrue);
    expect(tester.testTextInput.isVisible, isTrue);
    await tester.enterText(find.byType(TextField), 'draft');
    await tester.tap(find.byTooltip('Close search'));
    await tester.pumpAndSettle();
    expect(find.byType(SearchPage), findsNothing);
    expect(find.text('Open search'), findsOneWidget);
  });

  testWidgets('reselecting Search restores input focus without moving tabs', (
    tester,
  ) async {
    final reselection = ValueNotifier(0);
    addTearDown(reselection.dispose);
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: SearchPage(tabReselection: reselection),
      ),
    );
    await tester.pumpAndSettle();
    final filters = tester.getRect(
      find.byKey(const Key('search-header-filters')),
    );
    reselection.value++;
    await tester.pumpAndSettle();
    final focus = tester.widget<TextField>(find.byType(TextField)).focusNode!;
    expect(focus.hasFocus, isTrue);
    reselection.value++;
    focus.unfocus();
    await tester.pumpAndSettle();
    expect(focus.hasFocus, isTrue);
    expect(
      tester.getRect(find.byKey(const Key('search-header-filters'))),
      filters,
    );
  });

  testWidgets('only submitted queries are added to recent searches', (
    tester,
  ) async {
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    final searchField = find.byKey(const Key('search-field'));
    await tester.tap(searchField);
    await tester.pumpAndSettle();
    await tester.enterText(searchField, 'draft');
    await tester.enterText(find.byKey(const Key('search-field')), '');
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('recent-searches-list')), findsNothing);

    await tester.tap(searchField);
    await tester.pumpAndSettle();
    await tester.enterText(searchField, 'design systems');
    await tester.testTextInput.receiveAction(TextInputAction.search);
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('search-close')), findsOneWidget);
    // Submission dismisses editing immediately. Reopen before clearing.
    await tester.tap(searchField);
    await tester.pumpAndSettle();
    await tester.enterText(find.byKey(const Key('search-field')), '');
    await tester.pumpAndSettle();

    expect(find.byKey(const Key('recent-searches-list')), findsOneWidget);
    expect(find.text('design systems'), findsOneWidget);
  });

  testWidgets('recent searches can be rerun and cleared', (tester) async {
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const [
              'design systems',
              'launch plan',
            ]),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.byKey(const Key('recent-searches-list')), findsOneWidget);
    expect(find.text('Recent searches'), findsOneWidget);
    expect(find.text('design systems'), findsOneWidget);
    expect(find.text('launch plan'), findsOneWidget);
    expect(
      tester.getSize(find.byKey(const ValueKey('recent-search-0'))).height,
      greaterThanOrEqualTo(Grid.xl),
    );
    expect(
      tester.getSize(find.byKey(const ValueKey('recent-search-1'))).height,
      greaterThanOrEqualTo(Grid.xl),
    );

    await tester.tap(find.byKey(const ValueKey('recent-search-1')));
    await tester.pumpAndSettle();

    final searchField = find.byKey(const Key('search-field'));
    final input = tester.widget<TextField>(searchField);
    expect(input.controller?.text, 'launch plan');
    expect(input.focusNode?.hasFocus, isTrue);
    expect(find.text("No results for 'launch plan'"), findsOneWidget);

    await tester.enterText(find.byKey(const Key('search-field')), '');
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('recent-search-0')), findsOneWidget);
    expect(find.text('launch plan'), findsOneWidget);

    await tester.tap(find.byKey(const Key('clear-recent-searches')));
    await tester.pumpAndSettle();
    expect(find.byKey(const Key('recent-searches-list')), findsNothing);
    expect(
      find.descendant(
        of: find.byKey(const Key('search-empty-state')),
        matching: find.text('Search messages, channels, and people'),
      ),
      findsOneWidget,
    );
  });

  testWidgets('keeps recent searches scrollable above the keyboard', (
    tester,
  ) async {
    const keyboardInset = 300.0;
    const footerClearance = 102.0;

    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState.initial()),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const [
              'design systems',
              'launch plan',
            ]),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(
              padding: const EdgeInsets.only(bottom: footerClearance),
              viewInsets: const EdgeInsets.only(bottom: keyboardInset),
            ),
            child: const SearchPage(),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();
    await tester.tap(find.byKey(const Key('search-field')));
    await tester.pumpAndSettle();

    final recentSearches = tester.widget<ListView>(
      find.byKey(const Key('recent-searches-list')),
    );
    final padding = recentSearches.padding! as EdgeInsets;

    expect(padding.bottom, Grid.xl + footerClearance + keyboardInset);
  });

  testWidgets('keeps search results scrollable above the keyboard', (
    tester,
  ) async {
    const keyboardInset = 300.0;
    const footerClearance = 102.0;
    final state = SearchState(
      query: 'general',
      channelResults: [
        Channel(
          id: 'general',
          name: 'general',
          channelType: 'stream',
          visibility: 'open',
          description: 'General discussion',
          createdBy: 'test',
          createdAt: DateTime(2025),
          memberCount: 1,
          isMember: true,
        ),
      ],
    );

    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(
              padding: const EdgeInsets.only(bottom: footerClearance),
              viewInsets: const EdgeInsets.only(bottom: keyboardInset),
            ),
            child: const SearchPage(),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    final resultsPadding = tester.widget<SliverPadding>(
      find.descendant(
        of: find.byKey(const Key('search-results-list')),
        matching: find.byType(SliverPadding),
      ),
    );
    final padding = resultsPadding.padding as EdgeInsets;

    expect(padding.bottom, Grid.xl + footerClearance + keyboardInset);
  });

  testWidgets('keeps no-results feedback above the keyboard', (tester) async {
    const keyboardInset = 300.0;
    tester.view.physicalSize = const Size(320, 640);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);

    const query = 'missing';
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(
            () => _FakeSearchNotifier(const SearchState(query: query)),
          ),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(
              viewInsets: const EdgeInsets.only(bottom: keyboardInset),
            ),
            child: const SearchPage(),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    final noResults = find.byKey(const Key('search-no-results-state'));
    final message = find.text("No results for '$query'");
    final keyboardTop =
        tester.view.physicalSize.height / tester.view.devicePixelRatio -
        keyboardInset;

    expect(noResults, findsOneWidget);
    expect(tester.getBottomLeft(message).dy, lessThan(keyboardTop));
    expect(tester.takeException(), isNull);
  });

  testWidgets('same-name people results get distinct labels', (tester) async {
    final first = 'a' * 64, second = 'b' * 64, archived = 'c' * 64;
    // Tall enough that every row is built.
    tester.view.physicalSize = const Size(800, 4000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final state = SearchState(
      query: 'scout',
      channelResults: const [],
      userResults: [
        DirectoryUser(pubkey: archived, displayName: 'Scout'),
        DirectoryUser(pubkey: first, displayName: 'Scout'),
        DirectoryUser(pubkey: second, displayName: 'Scout'),
        for (var i = 0; i < 8; i++)
          DirectoryUser(pubkey: '$i' * 64, displayName: 'Scout fan $i'),
      ],
      messageResults: const [],
    );
    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
          channelsProvider.overrideWith(() => _FakeChannelsNotifier()),
          userCacheProvider.overrideWith(
            () => _FakeUserCacheNotifier(
              UserProfile(pubkey: first, displayName: 'Scout'),
            ),
          ),
          identityArchivesProvider.overrideWith((ref) async => {archived}),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    String title(String pubkey) => tester
        .widget<Text>(find.byKey(ValueKey('search-person-title-$pubkey')))
        .data!;
    expect(title(first), isNot(title(second)));
    expect(title(first), isNot('Scout'));
    // An archived person is left out, and does not take a live person's
    // place among the eight rows shown.
    final rows = find.byWidgetPredicate(
      (widget) =>
          widget.key is ValueKey<String> &&
          (widget.key! as ValueKey<String>).value.startsWith(
            'search-person-row-',
          ),
    );
    expect(find.byKey(ValueKey('search-person-row-$archived')), findsNothing);
    expect(rows, findsNWidgets(searchPeopleShown));
    expect(find.byKey(ValueKey('search-person-row-${'5' * 64}')), findsOne);
    expect(find.byKey(ValueKey('search-person-row-${'6' * 64}')), findsNothing);
  });

  testWidgets('uses compact content styles and keeps message time by author', (
    tester,
  ) async {
    late _FakeRecentSearchesNotifier recentSearches;
    final createdAt = DateTime.now().millisecondsSinceEpoch ~/ 1000 - 120;
    final state = SearchState(
      query: 'design',
      channelResults: [
        Channel(
          id: 'design',
          name: 'design',
          channelType: 'stream',
          visibility: 'open',
          description: 'Design discussion',
          createdBy: 'test',
          createdAt: DateTime(2025),
          memberCount: 4,
          isMember: true,
        ),
      ],
      userResults: const [
        DirectoryUser(
          pubkey: 'maya',
          displayName: 'Maya',
          nip05Handle: 'maya@example.com',
        ),
      ],
      messageResults: [
        SearchHit(
          eventId: 'message-1',
          content: 'The latest design is ready',
          kind: 9,
          pubkey: 'alice',
          channelName: 'design',
          createdAt: createdAt,
          score: 1,
        ),
      ],
    );

    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => recentSearches = _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
          channelsProvider.overrideWith(() => _FakeChannelsNotifier()),
          userCacheProvider.overrideWith(
            () => _FakeUserCacheNotifier(
              const UserProfile(
                pubkey: 'alice',
                displayName: 'Alice',
                nip05Handle: 'alice@example.com',
              ),
            ),
          ),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    final channelTitle = tester.widget<Text>(
      find.byKey(const ValueKey('search-channel-title-design')),
    );
    final personTitle = tester.widget<Text>(
      find.byKey(const ValueKey('search-person-title-maya')),
    );
    for (final title in [channelTitle, personTitle]) {
      expect(title.style?.fontSize, contentListTitleTextStyle.fontSize);
      expect(title.style?.fontWeight, contentListTitleTextStyle.fontWeight);
      expect(title.style?.height, contentListTitleTextStyle.height);
    }
    for (final label in ['channels', 'people', 'messages']) {
      final sectionLabel = tester.widget<Text>(
        find.byKey(ValueKey('search-section-$label')),
      );
      expect(
        sectionLabel.data,
        '${label[0].toUpperCase()}${label.substring(1)}',
      );
      expect(sectionLabel.style?.fontSize, activityContextTextStyle.fontSize);
      expect(
        sectionLabel.style?.fontWeight,
        activityContextTextStyle.fontWeight,
      );
      expect(sectionLabel.style?.letterSpacing, 0);
    }
    for (final rowKey in [
      'search-channel-row-design',
      'search-person-row-maya',
      'search-message-row-message-1',
    ]) {
      final row = tester.widget<ListTile>(find.byKey(ValueKey(rowKey)));
      expect(
        row.contentPadding,
        const EdgeInsets.symmetric(horizontal: Grid.gutter),
      );
    }
    for (final alignment in [
      ('channels', 'search-channel-leading-design'),
      ('people', 'search-person-leading-maya'),
      ('messages', 'search-message-avatar-message-1'),
    ]) {
      expect(
        tester
            .getTopLeft(find.byKey(ValueKey('search-section-${alignment.$1}')))
            .dx,
        tester.getTopLeft(find.byKey(ValueKey(alignment.$2))).dx,
      );
    }

    final authorFinder = find.byKey(
      const ValueKey('search-message-author-message-1'),
    );
    final usernameFinder = find.byKey(
      const ValueKey('search-message-username-message-1'),
    );
    final timestampFinder = find.byKey(
      const ValueKey('search-message-timestamp-message-1'),
    );
    final author = tester.widget<Text>(authorFinder);
    final username = tester.widget<Text>(usernameFinder);
    final timestamp = tester.widget<Text>(timestampFinder);
    expect(author.style?.fontSize, messageUsernameTextStyle.fontSize);
    expect(author.style?.fontWeight, messageUsernameTextStyle.fontWeight);
    expect(author.style?.height, messageUsernameTextStyle.height);
    expect(username.data, 'alice@example.com');
    expect(username.style?.fontSize, messageMetadataTextStyle.fontSize);
    expect(username.style?.fontWeight, FontWeight.w400);
    expect(username.style?.height, messageMetadataTextStyle.height);
    expect(timestamp.style?.fontSize, messageTimestampTextStyle.fontSize);
    expect(timestamp.style?.height, messageTimestampTextStyle.height);
    expect(
      (tester.getCenter(authorFinder).dy - tester.getCenter(timestampFinder).dy)
          .abs(),
      lessThan(1),
    );
    expect(
      (tester
                  .getTopLeft(
                    find.byKey(
                      const ValueKey('search-message-avatar-message-1'),
                    ),
                  )
                  .dy -
              tester.getTopLeft(authorFinder).dy)
          .abs(),
      lessThan(6),
    );

    final body = tester.widget<MessagePreview>(
      find.byKey(const ValueKey('search-message-body-message-1')),
    );
    expect(body.baseStyle?.fontSize, activityPreviewTextStyle.fontSize);
    expect(body.baseStyle?.height, activityPreviewTextStyle.height);
    expect(
      tester.widget<SmallAvatar>(find.byType(SmallAvatar)).size,
      compactMessageAvatarSize,
    );
    final contextLabel = tester.widget<Text>(find.text('Message in'));
    final channelLabel = tester.widget<Text>(
      find.byKey(const ValueKey('search-message-channel-message-1')),
    );
    expect(contextLabel.style?.fontSize, activityContextTextStyle.fontSize);
    expect(contextLabel.style?.height, activityContextTextStyle.height);
    expect(channelLabel.data, '#design');
    expect(channelLabel.style?.fontSize, activityContextTextStyle.fontSize);
    final channelChip = tester.widget<Container>(
      find.byWidgetPredicate(
        (widget) =>
            widget is Container &&
            widget.child is Text &&
            (widget.child as Text).key ==
                const ValueKey('search-message-channel-message-1'),
      ),
    );
    expect(
      (channelChip.decoration! as BoxDecoration).borderRadius,
      BorderRadius.circular(Radii.xs),
    );
    expect(
      tester
          .getTopLeft(
            find.byKey(const ValueKey('search-message-context-message-1')),
          )
          .dy,
      greaterThan(tester.getTopLeft(authorFinder).dy),
    );
    expect(
      tester
          .getTopLeft(
            find.byKey(const ValueKey('search-message-body-message-1')),
          )
          .dy,
      greaterThan(
        tester
            .getBottomLeft(
              find.byKey(const ValueKey('search-message-context-message-1')),
            )
            .dy,
      ),
    );

    await tester.tap(
      find.byKey(const ValueKey('search-message-row-message-1')),
    );
    await tester.pump();
    expect(recentSearches.searches, const ['design']);
  });

  testWidgets('renders channel-role bots in message previews', (tester) async {
    final channel = Channel(
      id: 'channel-1',
      name: 'general',
      channelType: 'stream',
      visibility: 'open',
      description: '',
      createdBy: 'test',
      createdAt: DateTime(2025),
      memberCount: 2,
      isMember: true,
    );
    // Mention tags carry exact 64-hex keys; readers ignore anything else.
    final agentPubkey = 'a9' * 32;
    const cachedProfile = UserProfile(pubkey: 'author-pubkey');
    final state = SearchState(
      query: 'helper',
      messageResults: [
        SearchHit(
          eventId: 'message-1',
          content: 'Ask @Helper Bot to investigate',
          kind: 9,
          pubkey: 'author-pubkey',
          channelId: channel.id,
          channelName: channel.name,
          createdAt: 1,
          score: 1,
          tags: [
            ['p', agentPubkey],
          ],
        ),
      ],
    );

    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
          channelsProvider.overrideWith(() => _FakeChannelsNotifier([channel])),
          userCacheProvider.overrideWith(
            () => _FakeUserCacheNotifier(cachedProfile),
          ),
          knownAgentPubkeysProvider.overrideWith((ref) => const {}),
          channelBotPubkeysProvider(
            channel.id,
          ).overrideWith((ref) async => {agentPubkey}),
          agentDirectoryDisplayNamesProvider.overrideWith(
            (ref) => {agentPubkey: 'Helper Bot'},
          ),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    final content = tester.widget<MessagePreview>(
      find.byKey(const ValueKey('search-message-body-message-1')),
    );
    expect(content.mentionNames, {agentPubkey: 'Helper Bot'});
    expect(content.agentMentionPubkeys, contains(agentPubkey));
    expect(find.byType(BuzzAgentIcon), findsOneWidget);
  });

  // A hit can come from a channel the loaded list lacks, such as an open
  // channel the user hasn't joined. It opens from the channel's own metadata
  // when the relay shares it, and otherwise says why it can't.
  for (final (name, shared, listFails, toast) in [
    ('opens its unlisted channel', true, false, null),
    (
      'explains a channel it cannot open',
      false,
      false,
      'Conversation not found here',
    ),
    // A failed channel list still leaves the channel's own metadata.
    ('opens its channel when the channel list failed', true, true, null),
    // Without the list, a missing channel may be one the user belongs to.
    (
      'reports a failure when the channel list failed',
      false,
      true,
      'Could not open the conversation',
    ),
  ]) {
    testWidgets('a message result $name', (tester) async {
      final relay = _ChannelMetadataRelaySession(
        shared
            ? {'treasury': _openChannelMetadata('treasury', 'treasury')}
            : {},
      );
      SharedPreferences.setMockInitialValues({});
      final prefs = await SharedPreferences.getInstance();
      await tester.pumpWidget(
        WidgetHelpers.testable(
          overrides: [
            searchProvider.overrideWith(
              () => _FakeSearchNotifier(
                const SearchState(
                  query: 'budget',
                  messageResults: [
                    SearchHit(
                      eventId: 'message-1',
                      content: 'The budget is ready',
                      kind: 9,
                      pubkey: 'alice',
                      channelId: 'treasury',
                      channelName: 'treasury',
                      createdAt: 1,
                      score: 1,
                    ),
                  ],
                ),
              ),
            ),
            recentSearchesProvider.overrideWith(
              () => _FakeRecentSearchesNotifier(const []),
            ),
            profileProvider.overrideWith(() => _FakeProfileNotifier()),
            channelsProvider.overrideWith(
              () => _FakeChannelsNotifier(const [], listFails),
            ),
            relaySessionProvider.overrideWith(() => relay),
            savedPrefsProvider.overrideWithValue(prefs),
            meGroupsProvider.overrideWith((ref) => const Stream.empty()),
          ],
          child: const SearchPage(),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(
        find.byKey(const ValueKey('search-message-row-message-1')),
      );
      await tester.pump();
      await tester.pump();

      expect(relay.metadataLookups.first, 'treasury');
      if (toast == null) {
        final page = tester.widget<ChannelDetailPage>(
          find.byType(ChannelDetailPage),
        );
        expect(page.channel.id, 'treasury');
        expect(page.channel.isMember, isFalse);
        expect(page.initialMessageId, 'message-1');
      } else {
        expect(find.byType(ChannelDetailPage), findsNothing);
        expect(find.text(toast), findsOneWidget);
      }
    });
  }

  // A message hit opens at that message, and a thread reply in its thread.
  // A reply also sent to the channel stays in the channel, and forum
  // channels keep opening as before.
  for (final (name, kind, channelType, tags, messageId, threadRootId) in [
    (
      'a channel message at that message',
      9,
      'stream',
      <List<String>>[],
      'hit-1',
      null,
    ),
    (
      'a thread reply in its thread',
      9,
      'stream',
      [
        [
          'e',
          'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          '',
          'root',
        ],
        [
          'e',
          'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          '',
          'reply',
        ],
      ],
      'hit-1',
      'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
    ),
    (
      'a reply sent to the channel in the channel',
      9,
      'stream',
      [
        [
          'e',
          'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          '',
          'root',
        ],
        [
          'e',
          'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
          '',
          'reply',
        ],
        ['broadcast', '1'],
      ],
      'hit-1',
      null,
    ),
    (
      'a forum comment in its forum',
      45003,
      'forum',
      <List<String>>[],
      null,
      null,
    ),
  ]) {
    for (final (wide, member) in [
      (false, true),
      (true, true),
      (false, false),
    ]) {
      testWidgets('opens $name (wide: $wide, member: $member)', (tester) async {
        if (wide) {
          tester.view.devicePixelRatio = 1;
          tester.view.physicalSize = const Size(951, 669);
          addTearDown(tester.view.reset);
        }
        final channel = Channel(
          id: 'ops',
          name: 'ops',
          channelType: channelType,
          visibility: 'open',
          description: '',
          createdBy: 'test',
          createdAt: DateTime(2025),
          memberCount: 1,
          isMember: member,
        );
        SharedPreferences.setMockInitialValues({});
        final prefs = await SharedPreferences.getInstance();
        await tester.pumpWidget(
          WidgetHelpers.testable(
            overrides: [
              searchProvider.overrideWith(
                () => _FakeSearchNotifier(
                  SearchState(
                    query: 'deploy',
                    channelResults: [channel],
                    messageResults: [
                      SearchHit(
                        eventId: 'hit-1',
                        content: 'Deploy is done',
                        kind: kind,
                        pubkey: 'alice',
                        channelId: 'ops',
                        channelName: 'ops',
                        createdAt: 1,
                        score: 1,
                        tags: tags,
                      ),
                    ],
                  ),
                ),
              ),
              recentSearchesProvider.overrideWith(
                () => _FakeRecentSearchesNotifier(const []),
              ),
              profileProvider.overrideWith(() => _FakeProfileNotifier()),
              channelsProvider.overrideWith(
                () => _FakeChannelsNotifier([channel]),
              ),
              relaySessionProvider.overrideWith(
                () => _ChannelMetadataRelaySession(const {}),
              ),
              savedPrefsProvider.overrideWithValue(prefs),
              meGroupsProvider.overrideWith((ref) => const Stream.empty()),
            ],
            child: wide
                ? const AdaptiveConversationDestination(child: SearchPage())
                : const SearchPage(),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(
          find.byKey(const ValueKey('search-message-row-hit-1')),
        );
        await tester.pump();
        await tester.pump();

        final page = tester.widget<ChannelDetailPage>(
          find.byType(ChannelDetailPage),
        );
        expect(page.channel.id, 'ops');
        expect(page.initialMessageId, messageId);
        expect(page.initialThreadRootId, threadRootId);
        expect(page.targetsAwaitWindow, messageId != null);
        // On a phone the thread replaces the channel, except for a
        // non-member, whose channel keeps Join beneath the thread.
        expect(
          page.initialThreadRouteBehavior,
          wide || !member
              ? InitialThreadRouteBehavior.push
              : InitialThreadRouteBehavior.replaceCurrentRoute,
        );
        if (wide) {
          // The pane rebuilds its detail after a new query unmounts the tile.
          ProviderScope.containerOf(
            tester.element(find.byType(SearchPage)),
          ).read(searchProvider.notifier).search('other');
          await tester.pump();
          expect(
            find.byKey(const ValueKey('search-message-row-hit-1')),
            findsNothing,
          );
          tester.view.physicalSize = const Size(1000, 700);
          await tester.pump();
          expect(
            tester
                .widget<ChannelDetailPage>(find.byType(ChannelDetailPage))
                .initialThreadRouteBehavior,
            InitialThreadRouteBehavior.push,
          );
        }
        if (messageId != null && !wide && member) {
          // The channel result opens without a target, so its unread anchor
          // reads at once rather than after the window.
          await tester.pageBack();
          await tester.pumpAndSettle();
          await tester.tap(
            find.byKey(const ValueKey('search-channel-row-ops')),
          );
          await tester.pump();
          await tester.pump();
          final channelPage = tester.widget<ChannelDetailPage>(
            find.byType(ChannelDetailPage),
          );
          expect(channelPage.initialMessageId, isNull);
          expect(channelPage.targetsAwaitWindow, isFalse);
        }
        await tester.pumpWidget(const SizedBox.shrink());
      });
    }
  }

  testWidgets('does not label an unjoined channel as having zero members', (
    tester,
  ) async {
    final state = SearchState(
      query: 'community',
      channelResults: [
        Channel(
          id: 'community-help',
          name: 'community-help',
          channelType: 'stream',
          visibility: 'open',
          description: 'Help from the community',
          createdBy: 'test',
          createdAt: DateTime(2025),
          memberCount: 0,
        ),
      ],
    );

    await tester.pumpWidget(
      WidgetHelpers.testable(
        overrides: [
          searchProvider.overrideWith(() => _FakeSearchNotifier(state)),
          recentSearchesProvider.overrideWith(
            () => _FakeRecentSearchesNotifier(const []),
          ),
          profileProvider.overrideWith(() => _FakeProfileNotifier()),
        ],
        child: const SearchPage(),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('Open'), findsOneWidget);
    expect(find.text('0 members'), findsNothing);
  });
}

Finder _nativeFilter(String label) => find.byWidgetPredicate(
  (widget) => widget is IosGlassNavigationButton && widget.label == label,
);

Future<void> _pressNativeFilter(WidgetTester tester, String label) async {
  final view = tester.widget<UiKitView>(
    find.descendant(of: _nativeFilter(label), matching: find.byType(UiKitView)),
  );
  // Simulate the engine creating this view, then deliver the native tap through
  // the same per-view channel used by the production UIKit control.
  const viewId = 42;
  view.onPlatformViewCreated!(viewId);
  await tester.pump();
  const channel = MethodChannel('buzz/navigation_glass/$viewId');
  await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
    channel.name,
    channel.codec.encodeMethodCall(const MethodCall('pressed')),
    (_) {},
  );
}

class _FakeSearchNotifier extends SearchNotifier {
  _FakeSearchNotifier(this.initialState);

  final SearchState initialState;

  @override
  SearchState build() => initialState;

  @override
  void search(String query) {
    state = SearchState(query: query.trim());
  }

  @override
  void clear() {
    state = const SearchState.initial();
  }
}

class _FakeRecentSearchesNotifier extends RecentSearchesNotifier {
  _FakeRecentSearchesNotifier(this.initialSearches);

  final List<String> initialSearches;
  List<String> get searches => state;

  @override
  List<String> build() => initialSearches;

  @override
  void record(String query) {
    final trimmed = query.trim();
    if (trimmed.isEmpty) return;
    state = [
      trimmed,
      ...state.where((item) => item.toLowerCase() != trimmed.toLowerCase()),
    ];
  }

  @override
  void clear() {
    state = const [];
  }
}

class _FakeProfileNotifier extends ProfileNotifier {
  @override
  Future<UserProfile?> build() async =>
      const UserProfile(pubkey: 'test', displayName: 'Test');
}

/// Answers kind:39000 lookups with [metas] and nothing else.
class _ChannelMetadataRelaySession extends RelaySessionNotifier {
  _ChannelMetadataRelaySession(this.metas);

  final Map<String, NostrEvent> metas;
  final metadataLookups = <String>[];

  @override
  SessionState build() => const SessionState(status: SessionStatus.connected);

  @override
  Future<List<NostrEvent>> fetchHistory(
    NostrFilter filter, {
    Duration timeout = const Duration(seconds: 8),
  }) async {
    if (!(filter.kinds.length == 1 && filter.kinds.single == 39000)) {
      return const [];
    }
    final ids = filter.tags['#d'] ?? const <String>[];
    metadataLookups.addAll(ids);
    return [for (final id in ids) ?metas[id]];
  }

  @override
  Future<void Function()> subscribe(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
  }) async => () {};

  @override
  Future<void Function()> subscribeWithStatus(
    NostrFilter filter,
    void Function(NostrEvent) onEvent, {
    void Function(String message)? onClosed,
    required void Function(RelaySubscriptionStatus status) onStatusChanged,
    bool resumeSince = true,
  }) async {
    onStatusChanged(RelaySubscriptionStatus.ready);
    return () {};
  }
}

NostrEvent _openChannelMetadata(String id, String name) => NostrEvent(
  id: 'meta-$id',
  pubkey: 'relay',
  createdAt: 2,
  kind: 39000,
  tags: [
    ['d', id],
    ['name', name],
    ['t', 'stream'],
    ['public'],
  ],
  content: '',
  sig: 'sig',
);

class _FakeChannelsNotifier extends ChannelsNotifier {
  _FakeChannelsNotifier([this.channels = const [], this.fails = false]);

  final List<Channel> channels;
  final bool fails;

  @override
  Future<List<Channel>> build() async =>
      fails ? throw StateError('channel list failed') : channels;
}

class _FakeDmActions implements ChannelActions {
  _FakeDmActions(this.dm, this.opened, this.waits);

  final Channel dm;
  final List<List<String>> opened;
  final List<bool> waits;

  @override
  Future<Channel> openDm({
    required List<String> pubkeys,
    bool waitForChannelList = true,
    bool includeHistory = false,
  }) async {
    opened.add(pubkeys);
    waits.add(waitForChannelList);
    return dm;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUserCacheNotifier extends UserCacheNotifier {
  _FakeUserCacheNotifier(this.profile);

  final UserProfile profile;

  @override
  Map<String, UserProfile> build() => {profile.pubkey: profile};
}
