import 'package:buzz/features/channels/agent_activity/working_bots_provider.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_identity_names_provider.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/members_sheet.dart';
import 'package:buzz/features/profile/user_status.dart';
import 'package:buzz/features/profile/user_status_cache_provider.dart';
import 'package:buzz/shared/identity_archives/identity_archives.dart';
import 'package:buzz/shared/identity_names/identity_names.dart';
import 'package:buzz/shared/identity_names/identity_names_provider.dart';
import 'package:buzz/shared/profile/user_cache_provider.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:buzz/shared/theme/buzz_icons.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

class _Cache extends UserCacheNotifier {
  @override
  Map<String, UserProfile> build() => {};
  @override
  Future<bool> preload(List<String> pubkeys) async => true;
}

class _Statuses extends UserStatusCacheNotifier {
  @override
  Map<String, UserStatus?> build() => {};
  @override
  void track(List<String> pubkeys) {}
}

String _key(int index) => index.toRadixString(16).padLeft(64, '0');

Future<void> _pump(
  WidgetTester tester,
  List<ChannelMember> members, {
  ValueChanged<String>? onTap,
  Set<String> archived = const {},
  Set<String> working = const {},
  String channelType = 'stream',
  Map<String, String> owners = const {},
  VoidCallback? onNamesRead,
}) async {
  final names = IdentityNameSources.empty.scope(
    members.map((m) => m.pubkey),
    fallbackNames: {for (final m in members) m.pubkey: m.displayName!},
  );
  await tester.pumpWidget(
    ProviderScope(
      overrides: [
        channelMembersProvider('channel').overrideWith((ref) async => members),
        channelIdentityNamesProvider('channel').overrideWith((ref) => names),
        userCacheProvider.overrideWith(_Cache.new),
        userStatusCacheProvider.overrideWith(_Statuses.new),
        workingBotPubkeysProvider('channel').overrideWith((ref) => working),
        identityArchivesProvider.overrideWith((ref) async => archived),
        identityNameSourcesProvider.overrideWith((ref) {
          onNamesRead?.call();
          return IdentityNameSources(agentOwners: owners);
        }),
      ],
      child: MaterialApp(
        theme: AppTheme.light(),
        home: Scaffold(
          body: Align(
            alignment: Alignment.bottomCenter,
            child: MembersSheet(
              channel: Channel(
                id: 'channel',
                name: 'Test',
                channelType: channelType,
                visibility: 'open',
                description: '',
                createdBy: _key(0),
                createdAt: DateTime(2026),
                memberCount: members.length,
              ),
              currentPubkey: _key(0),
              onMemberTap: (_, key) => onTap?.call(key),
            ),
          ),
        ),
      ),
    ),
  );
  if (working.isEmpty) {
    await tester.pumpAndSettle();
  } else {
    // A working indicator animates forever, so settle the data only.
    await tester.pump();
    await tester.pump();
  }
}

List<ChannelMember> _roster(int people, int bots) => [
  for (var i = 0; i < people + bots; i++)
    ChannelMember(
      pubkey: _key(i),
      role: i == 0
          ? 'owner'
          : i < people
          ? 'member'
          : 'bot',
      joinedAt: DateTime(2026),
      displayName: i < people ? 'Person $i' : 'Agent $i',
    ),
];

void main() {
  testWidgets('large groups mount nearby rows and can reach the final agent', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(390, 844);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.resetPhysicalSize);
    addTearDown(tester.view.resetDevicePixelRatio);
    await _pump(tester, _roster(100, 100));
    expect(find.text('People · 100'), findsOneWidget);
    expect(find.text('You'), findsOneWidget);
    expect(find.byType(ListTile).evaluate().length, lessThan(20));
    expect(find.text('Person 99'), findsNothing);
    final scrollable = find.descendant(
      of: find.byKey(const ValueKey('members-sheet-list')),
      matching: find.byType(Scrollable),
    );
    await tester.scrollUntilVisible(
      find.text('Person 99'),
      300,
      scrollable: scrollable,
      maxScrolls: 100,
    );
    expect(find.text('Person 99'), findsOneWidget);
    await tester.scrollUntilVisible(
      find.text('Agent 199'),
      300,
      scrollable: scrollable,
      maxScrolls: 100,
    );
    expect(find.text('Agent 199'), findsOneWidget);
    expect(find.byType(ListTile).evaluate().length, lessThan(20));
    expect(tester.takeException(), isNull);
  });

  testWidgets('short list keeps grouping, self label and person tap identity', (
    tester,
  ) async {
    String? selected;
    final semantics = tester.ensureSemantics();

    await _pump(tester, _roster(2, 1), onTap: (key) => selected = key);
    expect(find.text('People · 2'), findsOneWidget);
    expect(find.text('Agents · 1'), findsOneWidget);
    final agentIndex = tester.widget<IndexedSemantics>(
      find.ancestor(
        of: find.text('Agent 2'),
        matching: find.byType(IndexedSemantics),
      ),
    );
    expect(agentIndex.index, 2);
    expect(
      tester
          .widget<CustomScrollView>(
            find.byKey(const ValueKey('members-sheet-list')),
          )
          .semanticChildCount,
      3,
    );
    expect(find.text('You'), findsOneWidget);
    expect(find.bySemanticsLabel(RegExp('Person 1')), findsWidgets);
    await tester.tap(find.text('Person 1'));
    expect(selected, _key(1));
    semantics.dispose();
    expect(
      tester.getSize(find.byKey(const ValueKey('members-sheet-list'))).height,
      lessThan(400),
    );
    expect(tester.takeException(), isNull);
  });

  testWidgets('archived members get their own section and say so', (
    tester,
  ) async {
    final semantics = tester.ensureSemantics();
    // Person 1 and Agent 3 are archived.
    await _pump(
      tester,
      _roster(3, 2),
      archived: {_key(1), _key(3)},
      working: {_key(3), _key(4)},
    );
    List<String> titles() => [
      for (final tile in tester.widgetList<ListTile>(find.byType(ListTile)))
        (tile.title! as Text).data!,
    ];
    // Archived people, then archived agents, after People and Agents.
    expect(find.text('People \u00b7 2'), findsOne);
    expect(find.text('Agents \u00b7 1'), findsOne);
    expect(find.text('Archived \u00b7 2'), findsOne);
    expect(titles(), ['You', 'Person 2', 'Agent 4', 'Person 1', 'Agent 3']);
    expect(
      tester.getTopLeft(find.text('Archived \u00b7 2')).dy,
      greaterThan(tester.getTopLeft(find.text('Agent 4')).dy),
    );
    String subtitle(String name) =>
        ((tester
                    .widget<ListTile>(
                      find.ancestor(
                        of: find.text(name),
                        matching: find.byType(ListTile),
                      ),
                    )
                    .subtitle)!
                as Text)
            .data!;
    expect(subtitle('Person 1'), 'Archived \u00b7 Member');
    // An archived agent says Archived even while it reads as working.
    expect(subtitle('Agent 3'), 'Archived \u00b7 Agent');
    expect(subtitle('Person 2'), 'Member');
    expect(find.text('Working\u2026'), findsOne);
    expect(find.bySemanticsLabel(RegExp(r'Person 1[\s\S]*Archived')), findsOne);
    expect(
      find.bySemanticsLabel(RegExp(r'Person 2[\s\S]*Archived')),
      findsNothing,
    );
    semantics.dispose();
  });

  testWidgets('owner actions stay available after lazy scrolling', (
    tester,
  ) async {
    await _pump(tester, _roster(40, 1));
    final scrollable = find.descendant(
      of: find.byKey(const ValueKey('members-sheet-list')),
      matching: find.byType(Scrollable),
    );
    await tester.scrollUntilVisible(
      find.text('Person 39'),
      300,
      scrollable: scrollable,
      maxScrolls: 50,
    );
    final row = find.ancestor(
      of: find.text('Person 39'),
      matching: find.byType(ListTile),
    );
    await tester.tap(
      find.descendant(of: row, matching: find.byIcon(BuzzIcons.ellipsis)),
    );
    await tester.pumpAndSettle();
    expect(find.text('Role'), findsOneWidget);
    expect(find.text('Remove from conversation'), findsOneWidget);
    // Inspect only: do not invoke a membership mutation.
    Navigator.of(tester.element(find.text('Role'))).pop();
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(
      find.text('Agent 40'),
      100,
      scrollable: scrollable,
    );
    final agent = find.ancestor(
      of: find.text('Agent 40'),
      matching: find.byType(ListTile),
    );
    await tester.tap(
      find.descendant(of: agent, matching: find.byIcon(BuzzIcons.ellipsis)),
    );
    await tester.pumpAndSettle();
    expect(find.text('View activity'), findsOneWidget);
    expect(find.text('Role'), findsOneWidget);
    expect(
      tester
          .widget<SegmentedButton<String>>(find.byType(SegmentedButton<String>))
          .selected,
      {'member'},
    );
    expect(tester.takeException(), isNull);
  });

  testWidgets('in a DM, a person may remove any verified agent but no person', (
    tester,
  ) async {
    final roster = [
      for (final (i, role) in [
        (0, 'owner'),
        (1, 'member'),
        // The relay writes `member` for every DM participant.
        (2, 'member'),
        (3, 'bot'),
      ])
        ChannelMember(
          pubkey: _key(i),
          role: role,
          joinedAt: DateTime(2026),
          displayName: i >= 2 ? 'Agent $i' : 'Person $i',
        ),
    ];
    // Agent 3 has no verified owner, so the relay would refuse its removal.
    var reads = 0;
    await _pump(
      tester,
      roster,
      channelType: 'dm',
      owners: {_key(2): _key(1)},
      onNamesRead: () => reads++,
    );
    expect(reads, 1);
    Finder menuFor(String name) => find.descendant(
      of: find.ancestor(of: find.text(name), matching: find.byType(ListTile)),
      matching: find.byIcon(BuzzIcons.ellipsis),
    );
    expect(menuFor('Person 1'), findsNothing);
    await tester.tap(menuFor('Agent 3'));
    await tester.pumpAndSettle();
    expect(find.text('View activity'), findsOneWidget);
    expect(find.text('Remove from conversation'), findsNothing);
    Navigator.of(tester.element(find.text('View activity'))).pop();
    await tester.pumpAndSettle();
    await tester.tap(menuFor('Agent 2'));
    await tester.pumpAndSettle();
    expect(find.text('Remove from conversation'), findsOneWidget);
    // A DM has no roles to change.
    expect(find.text('Role'), findsNothing);
    expect(tester.takeException(), isNull);
  });

  testWidgets("a stream's members sheet does not watch identity name sources", (
    tester,
  ) async {
    var reads = 0;
    await _pump(tester, _roster(2, 1), onNamesRead: () => reads++);
    expect(reads, 0);
  });

  testWidgets('empty roster retains empty message', (tester) async {
    await _pump(tester, []);
    expect(find.text('No members found.'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });
}
