import 'dart:async';
import 'dart:convert';

import 'package:buzz/features/channels/channel_sections/channel_sections_manager.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_sections/channel_sections_provider.dart';
import 'package:buzz/features/channels/channel_filter/channel_filter_activity.dart';
import 'package:buzz/features/channels/channel_sections/section_reorder_sheet.dart';
import 'package:buzz/features/channels/channel_stars/channel_stars_provider.dart';
import 'package:buzz/features/channels/channel_stars/channel_stars_storage.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/me/me_page.dart';
import 'package:buzz/features/channels/me/me_unread_provider.dart';
import 'package:buzz/features/home/home_page.dart';
import 'package:buzz/shared/me/default_agent.dart';
import 'package:buzz/shared/me/me_assistants.dart';
import 'package:buzz/shared/me/me_groups.dart';
import 'package:buzz/shared/community/community.dart';
import 'package:buzz/shared/community/community_provider.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/theme/buzz_icons.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:shared_preferences_platform_interface/shared_preferences_platform_interface.dart';

import 'sidebar_sync_fixture.dart';

const _legacyChatId = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const _otherChatId = 'bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee';

/// Home renders desktop's unified sidebar once its records arrive: its
/// order, its filings across team and Solo rows, and no edits mobile can't
/// save.
void main() {
  testWidgets('Home renders workspaces and files Solo chats', (tester) async {
    tester.view.physicalSize = const Size(1170, 6000);
    tester.view.devicePixelRatio = 3;
    addTearDown(tester.view.reset);
    SharedPreferences.setMockInitialValues({});
    final orderStore = _OrderStore();
    final previousStore = SharedPreferencesStorePlatform.instance;
    SharedPreferencesStorePlatform.instance = orderStore;
    addTearDown(() => SharedPreferencesStorePlatform.instance = previousStore);
    final prefs = await SharedPreferences.getInstance();
    final relay = SidebarRelay();
    final soloUnread = _SoloUnread();
    // The relay this Home's config names; its store holds the heads below.
    relay.session.debugRelayUrl = 'https://relay.example';
    _viewer = relay.pubkey;
    final now = DateTime.now().millisecondsSinceEpoch ~/ 1000;
    // Before desktop's unified record, the legacy Team sections apply.
    relay.stored.add(
      relay.event('channel-sections', {
        'version': 1,
        // Stored out of display order, as a Move up leaves them.
        'sections': [
          {'id': 'old', 'name': 'Old', 'order': 1},
          {'id': 'newer', 'name': 'Newer', 'order': 0},
        ],
        'assignments': {'design-crit': 'old'},
      }, now - 60),
    );
    const community = 'https://relay.example';
    final soloCoordinate = MeGroups.coordinate(community);
    const savedGroups = MeGroups(
      groups: [
        // Shares Newer's ID, so Newer projects under another.
        {'id': 'newer', 'name': 'Focus', 'defaultTemplateId': ''},
        {'id': 'spare', 'name': 'Spare', 'defaultTemplateId': ''},
      ],
      assignments: {_legacyChatId: 'newer', _otherChatId: 'spare'},
      channels: [_legacyChatId],
    );
    relay.stored.add(
      relay.event(
        soloCoordinate,
        jsonDecode(savedGroups.encode(community)) as Object,
        now - 60,
        tags: [
          ['t', MeGroups.tag],
        ],
      ),
    );

    late ValueNotifier<VoidCallback?> newChat;
    await tester.pumpWidget(
      ProviderScope(
        retry: (_, _) => null,
        overrides: [
          savedPrefsProvider.overrideWithValue(prefs),
          relayConfigProvider.overrideWith(() => _Config(relay.keys.nsec)),
          relaySessionProvider.overrideWith(() => relay.session),
          activeCommunityProvider.overrideWith(
            (ref) async => Community(
              id: 'example',
              name: 'Example',
              relayUrl: 'https://relay.example',
              addedAt: DateTime(2026),
            ),
          ),
          channelsProvider.overrideWith(_Channels.new),
          channelFilterActivityProvider(
            'solo-scratch',
          ).overrideWith((_) => AsyncData(now - 8 * 86400)),
          defaultAgentProvider.overrideWith((ref) => Stream.value(null)),
          meAssistantsProvider.overrideWith((ref) async => []),
          channelStarsProvider.overrideWith(_Stars.new),
          channelPinsProvider.overrideWith(() => _Stars(id: 'pinned')),
          meUnreadChannelIdsProvider.overrideWith(() => soloUnread),
        ],
        child: MaterialApp(
          theme: AppTheme.light(),
          home: HomePage(
            settingsPageBuilder: (_) => const SizedBox(),
            onAgents: (_) {},
            defaultAgentBuilder: (_) => const SizedBox(),
            openBestieConversation: (_, _, _) async {},
            mePageBuilder: (_, chat, project) => MePage(
              sliver: true,
              newChatAction: newChat = chat,
              newWorkspaceAction: project,
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();

    Finder inList(String text) => find.descendant(
      of: find.byType(CustomScrollView),
      matching: find.text(text),
    );
    double top(String text) => tester.getTopLeft(inList(text)).dy;

    for (final label in ['Old', 'Solo']) {
      final header = find
          .ancestor(
            of: inList(label),
            matching: find.byType(label == 'Solo' ? InkWell : GestureDetector),
          )
          .first;
      final expandedTop = top(label);
      await tester.tap(inList(label));
      await tester.pumpAndSettle();
      expect(top(label), expandedTop);
      expect(
        tester.getBottomLeft(header).dy -
            tester.getBottomLeft(inList(label)).dy,
        closeTo(Grid.inventoryRowInset, 0.01),
      );
      expect(
        top(label) - tester.getTopLeft(header).dy,
        Grid.inventorySectionTopInset,
      );
      double chevronCenter(IconData icon) => tester
          .getCenter(find.descendant(of: header, matching: find.byIcon(icon)))
          .dy;
      expect(
        chevronCenter(BuzzIcons.chevronRight),
        tester.getCenter(inList(label)).dy,
      );
      await tester.tap(inList(label));
      await tester.pumpAndSettle();
      expect(
        chevronCenter(BuzzIcons.chevronDown),
        tester.getCenter(inList(label)).dy,
      );
      expect(top(label), expandedTop);
    }

    Future<void> openEdit() async {
      await tester.tap(find.byTooltip('Messages options'));
      await tester.pumpAndSettle();
      await tester.ensureVisible(find.text('Edit Sections'));
      await tester.tap(find.text('Edit Sections'));
      await tester.pump();
      expect(find.byType(ReorderableListView), findsNothing);
      await tester.pumpAndSettle();
    }

    await tester.tap(find.byTooltip('Messages options'));
    await tester.pumpAndSettle();
    expect(find.byType(BottomSheet), findsOneWidget);
    expect(find.byType(ReorderableListView), findsNothing);
    final view = find.byKey(const ValueKey('messages-display-View'));
    await tester.tap(view);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(MenuItemButton, 'Unreads'));
    await tester.pumpAndSettle();
    expect(find.text('Unreads'), findsOneWidget);
    await tester.tap(find.byTooltip('Discard changes'));
    await tester.pumpAndSettle();
    Future<void> openDisplay() async {
      await tester.tap(find.byTooltip('Messages options'));
      await tester.pumpAndSettle();
    }

    await openDisplay();
    expect(find.text('Unreads'), findsNothing);
    expect(find.text('Sort'), findsOneWidget);
    Future<void> choose(Finder control, String label) async {
      await tester.tap(control);
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(MenuItemButton, label));
      await tester.pumpAndSettle();
    }

    final sort = find.byKey(const ValueKey('messages-display-Sort'));
    await choose(sort, 'Recent');
    await choose(view, 'Unreads');
    expect(find.text('Section containers'), findsNothing);
    await tester.tap(find.byTooltip('Apply changes'));
    await tester.pumpAndSettle();
    expect(inList('general'), findsNothing);
    expect(inList('design-crit'), findsNothing);
    expect(inList('solo-scratch'), findsNothing);
    await openDisplay();
    expect(find.text('Recent'), findsOneWidget);
    expect(find.text('Unreads'), findsOneWidget);
    await choose(sort, 'Recent');
    await choose(view, 'All chats');
    await tester.tap(find.byTooltip('Apply changes'));
    await tester.pumpAndSettle();

    // Legacy sections stay editable, and their moves follow display order.
    expect(top('design-crit'), greaterThan(top('Old')));
    expect(top('Old'), greaterThan(top('Newer')));
    await openEdit();

    await tester.tap(find.byTooltip('Old actions'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Rename'));
    await tester.pumpAndSettle();
    expect(find.text('Rename Section'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Old actions'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Remove'));
    await tester.pumpAndSettle();
    expect(find.text('Delete "Old"?'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Discard order'));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Discard changes'), findsNothing);
    // Team actions follow the Team section, not the Solo project sharing its
    // ID.
    await openEdit();
    for (final header in ['Newer', 'Focus']) {
      expect(
        find.byTooltip('Move $header with the up and down arrow keys'),
        findsOneWidget,
      );
      await tester.tap(find.byTooltip('$header actions'));
      await tester.pumpAndSettle();
      expect(
        find.text('Rename'),
        header == 'Newer' ? findsOneWidget : findsNothing,
      );
      expect(
        find.text('Remove'),
        header == 'Newer' ? findsOneWidget : findsNothing,
      );
      expect(
        find.text('Delete workspace'),
        header == 'Focus' ? findsOneWidget : findsNothing,
      );
      await tester.tapAt(const Offset(1, 1));
      await tester.pumpAndSettle();
    }
    await tester.tap(find.byTooltip('Discard order'));
    await tester.pumpAndSettle();

    // A Solo project header tells a screen reader whether it is expanded.
    final semantics = tester.ensureSemantics();
    final focus = find.bySemanticsLabel('Focus');
    expect(
      tester.getSemantics(focus),
      isSemantics(isButton: true, hasExpandedState: true, isExpanded: true),
    );
    await tester.tap(inList('Focus'));
    await tester.pumpAndSettle();
    expect(
      tester.getSemantics(focus),
      isSemantics(isButton: true, hasExpandedState: true, isExpanded: false),
    );
    semantics.dispose();
    await tester.tap(inList('Focus'));
    await tester.pumpAndSettle();
    expect(top('legacy-solo-chat'), greaterThan(top('Focus')));
    expect(top('legacy-solo-chat'), lessThan(top('Spare')));

    Future<void> askToDelete(String name) async {
      await tester.tap(find.byTooltip('$name actions'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Delete workspace'));
      await tester.pumpAndSettle();
      expect(find.text('Delete “$name”?'), findsOneWidget);
    }

    await openEdit();
    await askToDelete('Focus');
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Focus actions'), findsOneWidget);
    expect(relay.published, isEmpty);

    await askToDelete('Focus');
    await tester.tap(find.text('Delete workspace'));
    await tester.pumpAndSettle();
    expect(
      find.descendant(
        of: find.byType(ReorderableListView),
        matching: find.text('Focus'),
      ),
      findsNothing,
    );
    expect(find.byTooltip('Newer actions'), findsOneWidget);
    await tester.tap(find.byTooltip('Discard order'));
    await tester.pumpAndSettle();
    expect(inList('Focus'), findsNothing);
    expect(inList('Newer'), findsOneWidget);
    expect(inList('Spare'), findsOneWidget);
    expect(top('legacy-solo-chat'), greaterThan(top('Solo')));
    expect(top('legacy-solo-chat'), lessThan(top('Team')));
    final saved = relay.published.single;
    expect(saved.getTagValue('d'), soloCoordinate);
    expect(
      relay.decrypt(saved),
      jsonDecode(
        const MeGroups(
          groups: [
            {'id': 'spare', 'name': 'Spare', 'defaultTemplateId': ''},
          ],
          assignments: {_otherChatId: 'spare'},
          channels: [_legacyChatId],
        ).encode(community),
      ),
    );

    await openEdit();
    await askToDelete('Spare');
    // Desktop saves its unified records; they arrive live.
    for (final head in [
      relay.event('channel-workspaces', {
        'version': 1,
        'sections': [
          {'id': 'launch', 'name': 'Launch', 'icon': '🚀', 'order': 0},
          {'id': 'later', 'name': 'Later', 'order': 1},
        ],
        'assignments': {'design-crit': 'launch', 'solo-plan': 'launch'},
        // Saved with Team above Solo. Later is newer than the reorder, so
        // it follows Launch.
        'sectionOrder': ['starred', 'group:launch', 'channels', 'solo', 'dms'],
        'legacyImportClosed': true,
      }, now),
      relay.event('channel-workspace-sort', {
        'version': 1,
        'groups': {'section:launch': 'recent'},
      }, now),
    ]) {
      relay
        ..stored.add(head)
        ..emit(head);
    }
    await tester.pumpAndSettle();
    await tester.tap(find.text('Delete workspace'));
    await tester.pumpAndSettle();
    expect(relay.published, [saved]);
    expect(
      find.text('Workspaces are now organized on desktop. Make changes there.'),
      findsOneWidget,
    );
    await tester.tap(find.byTooltip('Discard order'));
    await tester.pumpAndSettle();
    expect(inList('Old'), findsNothing);
    expect(inList('Spare'), findsNothing);

    expect(find.byTooltip('pinned'), findsOneWidget);
    expect(inList('Pins'), findsNothing);
    expect(
      tester.getCenter(find.byTooltip('pinned')).dy,
      lessThan(top('Launch')),
    );
    final order = [
      'Launch',
      'Later',
      'Team',
      'general',
      'Solo',
      'solo-scratch',
      'Direct messages',
    ];
    for (final (index, label) in order.indexed.skip(1)) {
      expect(
        top(label),
        greaterThan(top(order[index - 1])),
        reason: '$label follows ${order[index - 1]}',
      );
    }
    expect(find.byTooltip('Messages options'), findsOneWidget);
    for (final label in ['Solo', 'Direct messages', 'Team', 'Launch']) {
      expect(find.byTooltip('$label options'), findsNothing);
    }
    expect(
      tester.getTopLeft(find.byIcon(BuzzIcons.messageCircle).first).dx,
      tester.getTopLeft(find.byKey(const ValueKey('channel-icon-general'))).dx,
    );
    final emoji = tester.getRect(
      find.ancestor(of: inList('🚀'), matching: find.byType(FittedBox)).first,
    );
    final channelIcon = tester.getRect(
      find.byKey(const ValueKey('channel-icon-general')),
    );
    expect(inList('Starred'), findsOneWidget);
    expect(inList('solo-star'), findsOneWidget);
    expect(find.byTooltip('solo-star'), findsNothing);
    expect(
      tester.getTopLeft(inList('Later')).dx,
      tester.getTopLeft(inList('Team')).dx,
    );
    expect(emoji.center.dx, channelIcon.center.dx);
    expect(emoji.center.dy, tester.getCenter(inList('Launch')).dy);
    expect(emoji.size, channelIcon.size);
    expect(tester.getTopLeft(inList('Launch')).dx - emoji.right, 8);
    expect(tester.getTopLeft(inList('general')).dx - channelIcon.right, 8);
    expect(inList('solo-plan'), findsOneWidget);
    expect(top('solo-plan'), greaterThan(top('Unread')));
    expect(top('solo-plan'), lessThan(top('Launch')));
    soloUnread.setUnread(false);
    await tester.pumpAndSettle();
    // A workspace holds team and Solo rows alike, in desktop's sort.
    for (final filed in ['design-crit', 'solo-plan']) {
      expect(top(filed), greaterThan(top('Launch')));
      expect(top(filed), lessThan(top('Later')));
    }
    expect(top('solo-plan'), lessThan(top('design-crit')));
    expect(inList('No chats yet'), findsNothing);

    await tester.tap(inList('Launch'));
    await tester.pumpAndSettle();
    expect(inList('design-crit'), findsNothing);
    await tester.tap(inList('Launch'));
    await tester.pumpAndSettle();
    expect(inList('design-crit'), findsOneWidget);

    // Apply the Home filter across desktop-owned sections and Solo.
    soloUnread.setUnread(true);
    await tester.pumpAndSettle();
    await openDisplay();
    await choose(view, 'Unreads');
    await tester.tap(find.byTooltip('Apply changes'));
    await tester.pumpAndSettle();
    expect(inList('solo-plan'), findsOneWidget);
    expect(inList('design-crit'), findsNothing);
    expect(inList('solo-scratch'), findsNothing);
    expect(relay.published, [saved]);
    await openDisplay();
    await choose(view, 'Active');
    await choose(
      find.byKey(const ValueKey('messages-display-Active in the past')),
      '7 days',
    );
    await tester.tap(find.byTooltip('Apply changes'));
    await tester.pumpAndSettle();
    expect(inList('solo-scratch'), findsNothing);

    await openDisplay();
    await choose(view, 'All chats');
    await tester.tap(find.byTooltip('Apply changes'));
    await tester.pumpAndSettle();
    await openEdit();
    await tester.pumpAndSettle();
    expect(find.byTooltip('Launch actions'), findsNothing);
    expect(find.byTooltip('Later actions'), findsNothing);
    Finder handle(String id) => find.descendant(
      of: find.byKey(ValueKey(id)).last,
      matching: find.byIcon(BuzzIcons.menu2),
    );
    final haptics = <Object?>[];
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'HapticFeedback.vibrate') {
          haptics.add(call.arguments);
        }
        return null;
      },
    );
    addTearDown(
      () => tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        SystemChannels.platform,
        null,
      ),
    );
    final start = tester.getCenter(handle('solo'));
    final gesture = await tester.startGesture(start);
    await tester.pump();
    for (var step = 1; step <= 18; step++) {
      await gesture.moveTo(start - Offset(0, step * 10));
      await tester.pump(const Duration(milliseconds: 24));
    }
    await tester.pumpAndSettle();
    expect(haptics.first, 'HapticFeedbackType.mediumImpact');
    expect(haptics.skip(1), isNotEmpty);
    expect(haptics.skip(1), everyElement('HapticFeedbackType.selectionClick'));
    await gesture.up();
    await tester.pumpAndSettle();
    expect(
      tester.getCenter(handle('solo')).dy,
      lessThan(tester.getCenter(handle('channels')).dy),
    );

    const sectionIds = [
      'starred',
      'group:launch',
      'group:later',
      'channels',
      'solo',
      'dms',
    ];
    List<String> sheetOrder(Iterable<String> ids) => ids.toList()
      ..sort(
        (a, b) => tester
            .getCenter(handle(a))
            .dy
            .compareTo(tester.getCenter(handle(b)).dy),
      );
    final firstOrder = sheetOrder(sectionIds);
    // The signing identity owns the device-local order before a profile loads.
    final key = 'section-order:https://relay.example:${relay.pubkey}';
    final container = ProviderScope.containerOf(tester.element(handle('solo')));
    final orders = container.read(mobileSectionOrderProvider(key).notifier);
    final gate = Completer<void>();
    orderStore.gate = gate;
    await tester.tap(find.byTooltip('Save order'));
    await tester.pumpAndSettle();
    // Flutter's screen-reader reorder actions call this even with drag disabled.
    tester
        .widget<ReorderableListView>(find.byType(ReorderableListView))
        .onReorderItem!(0, 1);
    await tester.pump();
    expect(sheetOrder(sectionIds), firstOrder);
    expect(await orders.save(const [], firstOrder.reversed.toList()), isFalse);
    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(find.byType(ReorderableListView), findsOneWidget);
    gate.complete();
    await tester.pumpAndSettle();
    expect(prefs.getStringList(key), firstOrder);
    expect(await orders.save(const [], firstOrder.reversed.toList()), isFalse);

    // Reopen options from Messages after saving the order.
    await openEdit();
    await tester.pumpAndSettle();
    expect(sheetOrder(sectionIds), firstOrder);
    await tester.tap(find.byTooltip('Discard order'));
    await tester.pumpAndSettle();

    final stars = container.read(channelStarsProvider.notifier) as _Stars;
    stars.setStarred(false);
    await tester.pumpAndSettle();
    await openEdit();
    await tester.pumpAndSettle();
    expect(find.text('Starred'), findsOneWidget);

    final dmFocus = Focus.of(tester.element(handle('dms')));
    for (
      var n = 0;
      n < 2 * sectionIds.length + 4 && !dmFocus.hasPrimaryFocus;
      n++
    ) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
    }
    expect(dmFocus.hasPrimaryFocus, isTrue);
    final visibleOrder = firstOrder.toList();
    final from = visibleOrder.indexOf('dms');
    visibleOrder.insert(from - 1, visibleOrder.removeAt(from));
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowUp);
    await tester.pumpAndSettle();
    expect(sheetOrder(visibleOrder), visibleOrder);
    await tester.tap(find.byTooltip('Save order'));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Discard changes'), findsNothing);
    expect(prefs.getStringList(key), visibleOrder);
    expect(
      prefs.getStringList('section-order:https://relay.example:null'),
      isNull,
    );
    stars.setStarred(true);
    await tester.pumpAndSettle();
    final labels = {
      'starred': 'Starred',
      'group:launch': 'Launch',
      'group:later': 'Later',
      'channels': 'Team',
      'solo': 'Solo',
      'dms': 'Direct messages',
    };
    final rendered = labels.keys.toList()
      ..sort((a, b) => top(labels[a]!).compareTo(top(labels[b]!)));
    expect(rendered, visibleOrder);
    newChat.value!();
    await tester.pumpAndSettle();
    await tester.tap(find.byTooltip('Choose workspace'));
    await tester.pumpAndSettle();
    await tester.tap(
      find.widgetWithText(CheckedPopupMenuItem<String>, 'Later'),
    );
    await tester.pumpAndSettle();
    expect(find.byTooltip('Workspace: Later'), findsOneWidget);
    expect(relay.published, isEmpty);
    await tester.pageBack();
    await tester.pumpAndSettle();

    final base = relay.stored.firstWhere(
      (e) => e.getTagValue('d') == 'channel-workspaces',
    );
    final concurrent = relay.decrypt(base) as Map;
    concurrent['assignments']['design-crit'] = 'later';
    relay.stored.add(
      relay.event('channel-workspaces', concurrent, base.createdAt + 1),
    );
    await tester.longPress(inList('solo-plan'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Change workspace'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Later').last);
    await tester.pumpAndSettle();
    final saved = relay.decrypt(relay.published.last) as Map;
    expect(saved['assignments'], {
      'design-crit': 'later',
      'solo-plan': 'later',
    });
    expect(saved['legacyImportClosed'], true);
    expect(
      relay.writerQueries.where((c) => c == 'channel-workspaces'),
      hasLength(2),
    );
    final reads = relay.writerQueries.length;
    final writes = relay.published.length;
    await tester.longPress(inList('solo-plan'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Change workspace'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Later').last);
    await tester.pumpAndSettle();
    expect(relay.writerQueries, hasLength(reads));
    expect(relay.published, hasLength(writes));
    await container
        .read(channelSectionsProvider.notifier)
        .rememberFiling('solo-scratch', 'later');
    await tester.pumpAndSettle();
    expect(
      (relay.decrypt(relay.published.last)
          as Map)['assignments']['solo-scratch'],
      'later',
    );
    expect(container.read(channelSectionsProvider).pendingFilings, isEmpty);
    // The relay accepted the move, but its confirmation read failed.
    relay.replaceNextPublish = (event) {
      relay.writerFailures = 1;
      return event;
    };
    await container
        .read(channelSectionsProvider.notifier)
        .rememberFiling('ack-lost', 'later');
    await tester.pumpAndSettle();
    final sent = relay.published.last;
    final journalKey = prefs.getKeys().singleWhere(
      (key) => key.startsWith('workspace-filings:'),
    );
    final crypto = ChannelSectionsCrypto(relay.keys.nsec, relay.pubkey);
    final journal =
        jsonDecode(crypto.decrypt(prefs.getString(journalKey)!)) as Map;
    expect(journal['ack-lost']['mayHavePublished'], true);
    journal['ack-lost']['retryAt'] = 0;
    // An unsent intent also needs to respect a later desktop move.
    journal['solo-scratch'] = {
      'token': 'unsent',
      'previous': 'later',
      'target': 'launch',
      'mayHavePublished': false,
    };
    await prefs.setString(journalKey, crypto.encrypt(jsonEncode(journal)));
    final desktop = relay.decrypt(sent) as Map;
    desktop['assignments'].remove('solo-scratch');
    desktop['assignments'].remove('ack-lost');
    relay.stored.add(
      relay.event('channel-workspaces', desktop, sent.createdAt + 1),
    );
    container.invalidate(channelSectionsProvider);
    await tester.pumpAndSettle();
    expect(relay.published.last.id, sent.id);
    expect(container.read(channelSectionsProvider).pendingFilings, isEmpty);
    expect(
      container.read(channelSectionsProvider).filingErrors.keys,
      containsAll(['ack-lost', 'solo-scratch']),
    );

    const chat = '12345678-1234-1234-1234-123456789abc';
    const origin = 'https://relay.example';
    const legacy = MeGroups(
      groups: [
        {'id': 'later', 'name': 'Later', 'defaultTemplateId': ''},
      ],
      assignments: {chat: 'later'},
    );
    relay.stored.add(
      relay.event(
        MeGroups.coordinate(origin),
        jsonDecode(legacy.encode(origin)),
        sent.createdAt + 2,
      ),
    );
    relay.stored.add(
      relay.event('channel-workspaces', {
        'version': 1,
        'sections': [
          {'id': 'launch', 'name': 'Launch', 'order': 0},
        ],
        'assignments': {chat: 'launch'},
        'sectionOrder': ['group:launch'],
        'unifiedOnly': 'Ag',
      }, sent.createdAt + 2),
    );
    await container
        .read(channelSectionsProvider.notifier)
        .fileSoloChat(chat, null, 'launch');
    final unfiled = relay.decrypt(relay.published.last) as Map;
    expect(unfiled['unfiled'], contains(chat));
    await tester.pumpWidget(const SizedBox());
  });
}

late String _viewer;

Channel _channel(String id, {String? name, bool solo = false, int day = 1}) =>
    Channel(
      id: id,
      name: name ?? id,
      channelType: 'stream',
      visibility: 'private',
      labels: solo ? const ['buzz.solo'] : const [],
      description: '',
      createdBy: solo ? _viewer : 'other',
      createdAt: DateTime(2026),
      lastMessageAt: DateTime(2026, 1, day),
      memberCount: 2,
      isMember: true,
    );

class _Channels extends ChannelsNotifier {
  @override
  Future<List<Channel>> build() async => [
    _channel('general'),
    _channel('pinned'),
    _channel('solo-star', solo: true),
    _channel('design-crit'),
    // Newest in Launch, so Recent puts it above design-crit.
    _channel('solo-plan', solo: true, day: 9),
    _channel('solo-scratch', solo: true),
    _channel(_legacyChatId, name: 'legacy-solo-chat'),
  ];
}

class _Stars extends ChannelStarsNotifier {
  _Stars({this.id = 'solo-star'});
  final String id;

  @override
  ChannelStarsState build() => ChannelStarsState(
    isReady: true,
    store: ChannelStarStore(
      channels: {id: const ChannelStarEntry(starred: true, updatedAt: 1)},
    ),
  );

  void setStarred(bool starred) =>
      state = starred ? build() : const ChannelStarsState(isReady: true);
}

class _OrderStore extends InMemorySharedPreferencesStore {
  _OrderStore() : super.empty();

  Completer<void>? gate;

  @override
  Future<bool> setValue(String type, String key, Object value) async {
    if (key.startsWith('flutter.section-order:')) await gate?.future;
    return super.setValue(type, key, value);
  }
}

class _Config extends RelayConfigNotifier {
  _Config(this._nsec);
  final String _nsec;

  @override
  RelayConfig build() =>
      RelayConfig(baseUrl: 'https://relay.example', nsec: _nsec);
}

class _SoloUnread extends MeUnreadChannelIds {
  @override
  Set<String> build() => const {'solo-plan'};

  void setUnread(bool unread) => state = {if (unread) 'solo-plan'};
}
