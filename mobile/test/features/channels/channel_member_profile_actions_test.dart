import 'dart:async';
import 'dart:ui' show SemanticsAction;

import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/channel_member_profile_actions.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/shared/mentions/agent_identity_provider.dart';
import 'package:buzz/shared/profile/user_cache_provider.dart';
import 'package:buzz/shared/profile/user_profile.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';

class _Channels extends ChannelsNotifier {
  _Channels(this.channel);
  final Channel channel;
  @override
  Future<List<Channel>> build() async => [channel];
}

class _Actions extends Fake implements ChannelActions {
  final calls = <String>[];
  Completer<void>? pending;
  bool fail = false;

  @override
  Future<void> changeMemberRole({
    required String channelId,
    required String pubkey,
    required String role,
  }) async {
    calls.add('$channelId:$pubkey:$role');
    if (pending != null) await pending!.future;
    if (fail) throw Exception('rejected');
  }

  @override
  Future<void> removeMember({
    required String channelId,
    required String pubkey,
  }) async {
    calls.add('$channelId:$pubkey:remove');
    if (fail) throw Exception('rejected');
  }
}

Channel _channel({bool dm = false, bool archived = false}) => Channel(
  id: 'test',
  name: 'General',
  channelType: dm ? 'dm' : 'stream',
  visibility: 'private',
  description: '',
  createdBy: 'self',
  createdAt: DateTime(2025),
  memberCount: 3,
  archivedAt: archived ? DateTime(2025) : null,
);
ChannelMember _member(String pubkey, String role) =>
    ChannelMember(pubkey: pubkey, role: role, joinedAt: DateTime(2025));

Future<ProviderContainer> _pump(
  WidgetTester tester, {
  String actorRole = 'owner',
  String targetRole = 'member',
  String target = 'alice',
  String actor = 'self',
  bool dm = false,
  bool archived = false,
  bool inSheet = false,
  Map<String, String> owners = const {},
  _Actions? actions,
  Future<List<ChannelMember>> Function()? load,
}) async {
  final channel = _channel(dm: dm, archived: archived);
  await tester.pumpWidget(
    ProviderScope(
      overrides: [
        currentPubkeyProvider.overrideWithValue(actor),
        channelsProvider.overrideWith(() => _Channels(channel)),
        channelMembersProvider('test').overrideWith(
          (ref) async => load == null
              ? [_member(actor, actorRole), _member('alice', targetRole)]
              : await load(),
        ),
        agentOwnersProvider.overrideWith((ref) async => owners),
        channelActionsProvider.overrideWithValue(actions ?? _Actions()),
      ],
      child: MaterialApp(
        theme: AppTheme.light(),
        home: Scaffold(
          body: inSheet
              ? Builder(
                  builder: (context) => TextButton(
                    onPressed: () => showModalBottomSheet<void>(
                      context: context,
                      builder: (_) => ChannelMemberProfileActions(
                        channel: channel,
                        pubkey: target,
                      ),
                    ),
                    child: const Text('Open profile'),
                  ),
                )
              : ChannelMemberProfileActions(channel: channel, pubkey: target),
        ),
      ),
    ),
  );
  await tester.pump();
  if (inSheet) {
    await tester.tap(find.text('Open profile'));
    await tester.pumpAndSettle();
  }
  return ProviderScope.containerOf(
    tester.element(find.byType(ChannelMemberProfileActions)),
  );
}

void main() {
  for (final platform in [TargetPlatform.iOS, TargetPlatform.android]) {
    testWidgets(
      'same-name agents have distinct ${platform.name} removal confirmations',
      (tester) async {
        debugDefaultTargetPlatformOverride = platform;
        const bridge = MethodChannel('buzz/confirmation_dialog');
        final messages = <String>[];
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(bridge, (call) async {
              messages.add((call.arguments as Map)['message'] as String);
              return true;
            });
        final keys = ['a' * 64, 'b' * 64];
        final actions = _Actions();
        try {
          for (final key in keys) {
            await _pump(
              tester,
              target: key,
              actions: actions,
              inSheet: true,
              load: () async => [
                _member('self', 'owner'),
                for (final agent in keys)
                  ChannelMember(
                    pubkey: agent,
                    displayName: 'Scout',
                    role: 'bot',
                    joinedAt: DateTime(2025),
                  ),
              ],
            );
            await tester.tap(find.text('Remove from conversation'));
            await tester.pumpAndSettle();
            if (platform == TargetPlatform.android) {
              final dialog = tester.widget<AlertDialog>(
                find.byWidgetPredicate((widget) => widget is AlertDialog),
              );
              messages.add((dialog.content! as Text).data!);
              await tester.tap(find.text('Remove'));
              await tester.pumpAndSettle();
            }
          }
          expect(messages, hasLength(2));
          expect(messages.toSet(), hasLength(2));
          for (final message in messages) {
            expect(message, startsWith('Remove Scout · '));
          }
          expect(actions.calls, [for (final key in keys) 'test:$key:remove']);
        } finally {
          await tester.pumpWidget(const SizedBox());
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
              .setMockMethodCallHandler(bridge, null);
          debugDefaultTargetPlatformOverride = null;
        }
      },
    );
  }

  for (final confirmed in [false, true]) {
    testWidgets('iOS removal uses native confirmation: $confirmed', (
      tester,
    ) async {
      debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
      const bridge = MethodChannel('buzz/confirmation_dialog');
      final response = Completer<bool>();
      final calls = <MethodCall>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(bridge, (call) {
            calls.add(call);
            return response.future;
          });
      try {
        final actions = _Actions();
        await _pump(tester, actions: actions, inSheet: true);
        await tester.tap(find.text('Remove from conversation'));
        await tester.pumpAndSettle();
        expect(calls, hasLength(1));
        expect(calls.single.method, 'present');
        expect(
          calls.single.arguments,
          containsPair('title', 'Remove from conversation?'),
        );
        expect(calls.single.arguments, containsPair('confirmLabel', 'Remove'));
        expect(calls.single.arguments, containsPair('cancelLabel', 'Cancel'));
        expect(calls.single.arguments, containsPair('destructive', true));
        expect(find.byType(AlertDialog), findsNothing);
        expect(actions.calls, isEmpty);
        response.complete(confirmed);
        await tester.pumpAndSettle();
        expect(actions.calls, confirmed ? ['test:alice:remove'] : isEmpty);
        expect(
          find.byType(ChannelMemberProfileActions),
          confirmed ? findsNothing : findsOneWidget,
        );
      } finally {
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(bridge, null);
        debugDefaultTargetPlatformOverride = null;
      }
    });
  }

  testWidgets('successful removal closes the member sheet', (tester) async {
    final actions = _Actions();
    await _pump(tester, actions: actions, inSheet: true);
    await tester.tap(find.text('Remove from conversation'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Remove'));
    await tester.pumpAndSettle();
    expect(actions.calls, ['test:alice:remove']);
    expect(find.byType(ChannelMemberProfileActions), findsNothing);
    expect(find.text('Open profile'), findsOneWidget);
  });
  testWidgets('role action follows the refreshed roster', (tester) async {
    var role = 'member';
    final actions = _Actions();
    final container = await _pump(
      tester,
      actions: actions,
      load: () async => [_member('self', 'owner'), _member('alice', role)],
    );
    await tester.tap(find.text('Make conversation admin'));
    await tester.pumpAndSettle();
    role = 'admin';
    container.invalidate(channelMembersProvider('test'));
    await tester.pumpAndSettle();
    expect(find.text('Make conversation admin'), findsNothing);
    await tester.tap(find.text('Change to member'));
    await tester.pumpAndSettle();
    expect(actions.calls, ['test:alice:admin', 'test:alice:member']);

    // An owned agent demoted to ordinary membership is now reported as bot.
    // That label must not remove the owner's ability to promote it again.
    role = 'bot';
    container.invalidate(channelMembersProvider('test'));
    await tester.pumpAndSettle();
    expect(find.text('Make conversation admin'), findsOneWidget);
  });
  group('in a DM', () {
    // Ownership comes from verified naming facts, which need hex keys.
    final me = 'e' * 64, agent = 'c' * 64;
    Future<ProviderContainer> pumpDm(
      WidgetTester tester, {
      String targetRole = 'bot',
      Map<String, String> owners = const {},
      bool inSheet = false,
      _Actions? actions,
      Future<List<ChannelMember>> Function()? load,
    }) => _pump(
      tester,
      dm: true,
      actor: me,
      target: agent,
      actorRole: 'member',
      targetRole: targetRole,
      owners: owners,
      inSheet: inSheet,
      actions: actions,
      load:
          load ??
          () async => [_member(me, 'member'), _member(agent, targetRole)],
    );

    testWidgets('the owner removes their own agent after confirming', (
      tester,
    ) async {
      final actions = _Actions();
      await pumpDm(
        tester,
        owners: {agent: me.toUpperCase()},
        inSheet: true,
        actions: actions,
      );
      expect(find.text('Make conversation admin'), findsNothing);
      await tester.tap(find.text('Remove from conversation'));
      await tester.pumpAndSettle();
      expect(find.text('Remove from conversation?'), findsOneWidget);
      expect(find.textContaining('from this conversation?'), findsOneWidget);
      await tester.tap(find.text('Remove'));
      await tester.pumpAndSettle();
      expect(actions.calls, ['test:$agent:remove']);
      expect(find.byType(ChannelMemberProfileActions), findsNothing);
    });

    testWidgets('a removal that can no longer be checked says to retry', (
      tester,
    ) async {
      final actions = _Actions();
      var loads = 0;
      final container = await pumpDm(
        tester,
        owners: {agent: me},
        inSheet: true,
        actions: actions,
        load: () => loads++ == 0
            ? Future.value([_member(me, 'member'), _member(agent, 'bot')])
            : Completer<List<ChannelMember>>().future,
      );
      await tester.tap(find.text('Remove from conversation'));
      await tester.pumpAndSettle();
      // The roster starts reloading while the confirmation is open.
      container.invalidate(channelMembersProvider('test'));
      await tester.tap(find.text('Remove'));
      await tester.pump();
      expect(actions.calls, isEmpty);
      expect(
        find.text('Could not remove this agent. Please try again.'),
        findsOneWidget,
      );
    });

    testWidgets(
      'an owned agent outside the directory gets Remove once its verified profile loads',
      (tester) async {
        final container = await pumpDm(tester);
        await tester.pumpAndSettle();
        expect(find.text('Remove from conversation'), findsNothing);
        container
            .read(userCacheProvider.notifier)
            .put(
              UserProfile(pubkey: agent, displayName: 'Scout', ownerPubkey: me),
            );
        await tester.pumpAndSettle();
        expect(find.text('Remove from conversation'), findsOneWidget);
      },
    );

    testWidgets('anyone in the DM removes another person\'s agent', (
      tester,
    ) async {
      final actions = _Actions();
      await pumpDm(
        tester,
        owners: {agent: 'd' * 64},
        inSheet: true,
        actions: actions,
      );
      await tester.tap(find.text('Remove from conversation'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('Remove'));
      await tester.pumpAndSettle();
      expect(actions.calls, ['test:$agent:remove']);
    });

    for (final scenario in ['unowned', 'person', 'agent viewer', 'outsider']) {
      testWidgets('no Remove for $scenario', (tester) async {
        await pumpDm(
          tester,
          targetRole: scenario == 'person' ? 'member' : 'bot',
          owners: {
            // A person has no verified owner; even an admin viewer is no use.
            if (scenario != 'unowned' && scenario != 'person') agent: 'd' * 64,
            // An agent viewing the DM may remove only agents it owns.
            if (scenario == 'agent viewer') me: 'd' * 64,
          },
          load: scenario == 'outsider'
              ? () async => [_member(agent, 'bot')]
              : null,
        );
        await tester.pumpAndSettle();
        expect(find.text('Remove from conversation'), findsNothing);
        expect(find.text('Remove from conversation'), findsNothing);
      });
    }
  });
  for (final role in ['member', 'admin', 'guest', 'bot']) {
    testWidgets('management rows for $role', (tester) async {
      await _pump(tester, targetRole: role);
      expect(
        find.text('Make conversation admin'),
        role == 'admin' ? findsNothing : findsOneWidget,
      );
      expect(
        find.text('Change to member'),
        role == 'admin' ? findsOneWidget : findsNothing,
      );
      expect(
        find.text('Make member'),
        role == 'guest' ? findsOneWidget : findsNothing,
      );
      expect(find.text('Remove from conversation'), findsOneWidget);
    });
  }
  for (final scenario in [
    'member viewer',
    'self',
    'owner',
    'dm',
    'archived',
    'missing',
    'loading',
    'error',
  ]) {
    testWidgets('hides management for $scenario', (tester) async {
      await _pump(
        tester,
        actorRole: scenario == 'member viewer' ? 'member' : 'admin',
        targetRole: scenario == 'owner' ? 'owner' : 'member',
        target: scenario == 'self'
            ? 'self'
            : scenario == 'missing'
            ? 'absent'
            : 'alice',
        dm: scenario == 'dm',
        archived: scenario == 'archived',
        load: scenario == 'loading'
            ? () => Completer<List<ChannelMember>>().future
            : scenario == 'error'
            ? () => Future.error(Exception('offline'))
            : null,
      );
      expect(find.text('Make conversation admin'), findsNothing);
      expect(find.text('Remove from conversation'), findsNothing);
    });
  }
  testWidgets('role updates block duplicates and show rejection', (
    tester,
  ) async {
    final semantics = tester.ensureSemantics();
    try {
      final actions = _Actions()
        ..pending = Completer<void>()
        ..fail = true;
      await _pump(tester, actions: actions);
      await tester.tap(find.text('Make conversation admin'));
      await tester.pump();
      final pending = find.bySemanticsLabel('Updating member');
      expect(pending, findsOneWidget);
      expect(
        tester
            .getSemantics(pending)
            .getSemanticsData()
            .flagsCollection
            .isLiveRegion,
        isTrue,
      );
      expect(find.bySemanticsLabel('Updating…'), findsNothing);
      for (final label in [
        'Make conversation admin',
        'Remove from conversation',
      ]) {
        expect(
          tester
              .getSemantics(find.text(label))
              .getSemanticsData()
              .hasAction(SemanticsAction.tap),
          isFalse,
        );
      }
      await tester.tap(find.text('Make conversation admin'));
      expect(actions.calls, ['test:alice:admin']);
      actions.pending!.complete();
      await tester.pumpAndSettle();
      expect(
        find.text('Could not change this role. Please try again.'),
        findsOneWidget,
      );
      expect(pending, findsNothing);
      final error = find.bySemanticsLabel(
        'Could not change this role. Please try again.',
      );
      expect(error, findsOneWidget);
      expect(
        tester
            .getSemantics(error)
            .getSemanticsData()
            .flagsCollection
            .isLiveRegion,
        isTrue,
      );
      expect(
        tester
            .getSemantics(find.text('Make conversation admin'))
            .getSemanticsData()
            .hasAction(SemanticsAction.tap),
        isTrue,
      );
    } finally {
      semantics.dispose();
    }
  });
  testWidgets('removal requires confirmation and reports rejection', (
    tester,
  ) async {
    final actions = _Actions()..fail = true;
    await _pump(tester, actions: actions);
    await tester.tap(find.text('Remove from conversation'));
    await tester.pumpAndSettle();
    expect(actions.calls, isEmpty);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(actions.calls, isEmpty);
    await tester.tap(find.text('Remove from conversation'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Remove'));
    await tester.pumpAndSettle();
    expect(actions.calls, ['test:alice:remove']);
    expect(
      find.text('Could not remove this person. Please try again.'),
      findsOneWidget,
    );
  });
  testWidgets('revoked authority while confirming never submits removal', (
    tester,
  ) async {
    var role = 'admin';
    final actions = _Actions();
    final container = await _pump(
      tester,
      actions: actions,
      load: () async => [_member('self', role), _member('alice', 'member')],
    );
    await tester.tap(find.text('Remove from conversation'));
    await tester.pumpAndSettle();
    role = 'member';
    container.invalidate(channelMembersProvider('test'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Remove'));
    await tester.pumpAndSettle();
    expect(actions.calls, isEmpty);
  });
}
