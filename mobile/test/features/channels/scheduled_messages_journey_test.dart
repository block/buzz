import 'dart:async';
import 'dart:convert';
import 'dart:isolate';

import 'package:buzz/features/activity/activity_page.dart';
import 'package:buzz/features/channels/agent_activity/observer_models.dart';
import 'package:buzz/features/channels/agent_activity/observer_subscription.dart';
import 'package:buzz/features/channels/channel.dart';
import 'package:buzz/features/channels/channel_detail_page.dart';
import 'package:buzz/features/channels/channel_management_provider.dart';
import 'package:buzz/features/channels/channels_provider.dart';
import 'package:buzz/features/channels/compose_bar.dart';
import 'package:buzz/features/channels/me/me_messages_provider.dart';
import 'package:buzz/features/channels/queued_follow_up_row.dart';
import 'package:buzz/features/channels/timeline_message.dart';
import 'package:buzz/shared/crypto/event_signing.dart';
import 'package:buzz/shared/drafts/compose_drafts_provider.dart';
import 'package:buzz/shared/hosted/hosted_relay_auth.dart';
import 'package:buzz/shared/http/app_http_client.dart';
import 'package:buzz/shared/me/me_assistants.dart';
import 'package:buzz/shared/me/me_groups.dart';
import 'package:buzz/shared/me/me_sync.dart';
import 'package:buzz/shared/mentions/agent_identity_provider.dart';
import 'package:buzz/shared/relay/relay.dart';
import 'package:buzz/shared/relay/relay_author_provider.dart';
import 'package:buzz/shared/scheduled/scheduled_presentation.dart';
import 'package:buzz/shared/scheduled/scheduled_queue.dart';
import 'package:buzz/shared/scheduled/scheduled_relay.dart';
import 'package:buzz/shared/theme/theme.dart';
import 'package:crypto/crypto.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hooks_riverpod/hooks_riverpod.dart';
import 'package:hooks_riverpod/misc.dart';
import 'package:http/http.dart' as http;
import 'package:http/testing.dart';
import 'package:image_picker/image_picker.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:shared_preferences_platform_interface/shared_preferences_platform_interface.dart';

import '../../helpers/fake_relay.dart';

const _channelId = 'cffece23-7e37-4953-82ff-2d97f6072b38';
const _root =
    'a000000000000000000000000000000000000000000000000000000000000000';
const _parent =
    'b000000000000000000000000000000000000000000000000000000000000000';

final _samA = '1' * 64;
final _samB = '2' * 64;
final _alex = '3' * 64;
final _agent = '4' * 64;

void main() {
  for (final edit in [false, true]) {
    testWidgets(
      'recovered Solo draft queues behind earlier follow-ups (edited: $edit)',
      (tester) async {
        SharedPreferences.setMockInitialValues({'solo-queue-follow-ups': true});
        final prefs = await SharedPreferences.getInstance();
        final relay = FakeRelay();
        final server = _QueueBoundary(relay.pubkey);
        final activity = _SoloActivity();
        final channel = Channel(
          id: _channelId,
          name: 'Example Solo',
          channelType: 'stream',
          visibility: 'private',
          labels: const ['buzz.solo'],
          description: '',
          createdBy: relay.pubkey,
          createdAt: DateTime(2026),
          memberCount: 2,
          isMember: true,
        );
        const imageUrl = 'https://relay.test/media/image.png';
        final scheduled = relay.sign(
          kind: EventKind.streamMessage,
          author: relay.keys,
          content: '@Agent ![report]($imageUrl)',
          createdAt:
              DateTime.now()
                  .add(const Duration(hours: 1))
                  .millisecondsSinceEpoch ~/
              1000,
          tags: [
            ['h', _channelId],
            ['p', _agent],
            ['mention', _agent],
            ['imeta', 'url $imageUrl', 'm image/png'],
          ],
        );
        const queueId = 'c1612a94-4403-40a9-becd-0251196c7390';
        server.rows[queueId] = {
          'id': queueId,
          'revision': 1,
          'event': scheduled.toJson(),
          'send_at': scheduled.createdAt,
          'status': 'scheduled',
        };
        await tester.pumpWidget(
          ProviderScope(
            overrides: [
              ...relay.overrides,
              ...server.overrides,
              savedPrefsProvider.overrideWithValue(prefs),
              appLifecycleProvider.overrideWith(_Resumed.new),
              recoverScheduledDraftProvider.overrideWithValue(
                recoverScheduledDraft,
              ),
              channelsProvider.overrideWith(() => _ChannelDirectory(channel)),
              channelDetailsProvider(
                _channelId,
              ).overrideWith((_) async => ChannelDetails.fromChannel(channel)),
              meGroupsProvider.overrideWith(
                (_) => Stream.value(const MeGroups()),
              ),
              meAssistantsProvider.overrideWith(
                (_) async => [
                  AgentDirectoryEntry(pubkey: _agent, displayName: 'Agent'),
                ],
              ),
              meAssistantOwnershipProvider(
                _agent,
              ).overrideWith((_) async => true),
              channelMembersProvider(_channelId).overrideWith(
                (_) async => [
                  ChannelMember(
                    pubkey: _agent,
                    role: 'bot',
                    joinedAt: DateTime(2026),
                    displayName: 'Agent',
                  ),
                ],
              ),
              observerRelayProvider.overrideWith(() => activity),
            ],
            child: MaterialApp(
              theme: AppTheme.light(),
              builder: (context, child) => MediaQuery(
                data: MediaQuery.of(context).copyWith(disableAnimations: true),
                child: child!,
              ),
              home: ChannelDetailPage(
                channel: channel,
                initialAssistant: _agent,
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final composer = find.byType(ComposeBar);
        final context = tester.element(composer);
        final container = ProviderScope.containerOf(context);
        final field = find.descendant(
          of: composer,
          matching: find.byType(EditableText),
        );
        Future<void> openEditor() async {
          if (field.evaluate().isEmpty) {
            await tester.tap(
              find.byKey(const ValueKey('collapsed-composer-input')),
            );
            await tester.pumpAndSettle();
          }
        }

        Future<void> appendToDraft(String text) async {
          await tester.showKeyboard(field);
          final editor = tester.widget<EditableText>(field).controller;
          final edited = '${editor.text}$text';
          tester.testTextInput.updateEditingValue(
            TextEditingValue(
              text: edited,
              selection: TextSelection.collapsed(offset: edited.length),
            ),
          );
          await tester.pumpAndSettle();
        }

        Iterable<NostrEvent> sent() => relay.published.where(
          (event) => event.kind == EventKind.streamMessage,
        );
        activity.setTurn(seq: 1, running: true);
        await tester.pumpAndSettle();
        await openEditor();
        await tester.enterText(field, 'Earlier follow-up');
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        expect(find.byType(QueuedFollowUpRow), findsOneWidget);
        expect(sent(), isEmpty);

        openScheduledActivity(context);
        await tester.pumpAndSettle();
        await tester.tap(find.byTooltip('Scheduled message actions'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Move to drafts'));
        await tester.pumpAndSettle();
        await tester.tap(find.text('Move to drafts').last);
        await tester.pumpAndSettle();
        expect(server.rows, isEmpty);
        await tester.binding.handlePopRoute();
        await tester.pumpAndSettle();
        await openEditor();
        final draft = tester.widget<EditableText>(field).controller.text;
        expect(draft, scheduled.content);
        if (edit) await appendToDraft(' later');
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        expect(sent(), isEmpty, reason: 'the recovered draft waits for Solo');
        expect(find.byType(QueuedFollowUpRow), findsNWidgets(2));
        expect(container.read(composeDraftsProvider), isEmpty);
        if (edit) {
          await tester.tap(find.text('${scheduled.content} later'));
          await tester.pumpAndSettle();
          await appendToDraft(' today');
          await tester.sendKeyEvent(LogicalKeyboardKey.enter);
          await tester.pumpAndSettle();
          expect(sent(), isEmpty);
          expect(find.byType(QueuedFollowUpRow), findsNWidgets(2));
        }

        activity.setTurn(seq: 2, running: false);
        await tester.pumpAndSettle();
        expect(sent().single.content, 'Earlier follow-up');
        final ok = relay.holdOk();
        final echo = relay.holdEcho();
        activity.setTurn(seq: 3, running: false);
        await tester.pump();
        await tester.pump();
        final message = sent().last;
        expect(sent(), hasLength(2));
        expect(
          message.content,
          edit ? '${scheduled.content} later today' : scheduled.content,
        );
        expect(message.tags, scheduled.tags);
        expect(
          container
              .read(meMessagesProvider(_channelId))
              .requireValue
              .any((event) => event.id == message.id),
          isTrue,
          reason: 'the optimistic row is visible in Solo before the relay echo',
        );
        ok.complete();
        echo.complete();
        await tester.pumpAndSettle();
        expect(find.byType(QueuedFollowUpRow), findsNothing);
      },
    );
  }

  for (final platform in [TargetPlatform.android, TargetPlatform.iOS]) {
    testWidgets(
      'schedule, edit, reschedule and recover a thread draft on $platform',
      (tester) async {
        SharedPreferences.setMockInitialValues({});
        final prefs = await SharedPreferences.getInstance();
        final relay = FakeRelay();
        final server = _QueueBoundary(relay.pubkey);
        final channel = Channel(
          id: _channelId,
          name: 'Example',
          channelType: 'stream',
          visibility: 'open',
          description: '',
          createdBy: relay.pubkey,
          createdAt: DateTime(2026),
          memberCount: 1,
          isMember: true,
        );
        final sent = <String>[];
        final upload = _AttachmentUpload();
        final prefill = ValueNotifier<List<TimelineMessage>?>(null);
        final roster = [
          for (final (key, label) in [
            (_samA, 'Sam'),
            (_samB, 'Sam'),
            (_alex, 'Alex'),
          ])
            ChannelMember(
              pubkey: key,
              role: 'member',
              joinedAt: DateTime(2026),
              displayName: label,
            ),
          ChannelMember(
            pubkey: _agent,
            role: 'bot',
            joinedAt: DateTime(2026),
            displayName: 'Agent',
          ),
        ];
        await tester.pumpWidget(
          ProviderScope(
            overrides: [
              ...relay.overrides,
              ...server.overrides,
              openScheduledActivityProvider.overrideWithValue(
                openScheduledActivity,
              ),
              editScheduledMessageProvider.overrideWithValue(
                showScheduledMessageEditSheet,
              ),
              recoverScheduledDraftProvider.overrideWithValue(
                recoverScheduledDraft,
              ),
              savedPrefsProvider.overrideWithValue(prefs),
              channelsProvider.overrideWith(() => _ChannelDirectory(channel)),
              channelMembersProvider(
                _channelId,
              ).overrideWith((_) async => roster),
              mediaUploadServiceProvider.overrideWithValue(upload),
            ],
            child: MaterialApp(
              theme: AppTheme.light(),
              builder: (context, child) => MediaQuery(
                data: MediaQuery.of(context).copyWith(
                  disableAnimations: true,
                  textScaler: TextScaler.linear(1.25),
                ),
                child: child!,
              ),
              home: Scaffold(
                body: Align(
                  alignment: Alignment.bottomCenter,
                  child: ValueListenableBuilder(
                    valueListenable: prefill,
                    builder: (_, messages, _) => ComposeBar(
                      channelId: _channelId,
                      schedulingChannel: channel,
                      rootId: _root,
                      threadHeadId: _parent,
                      prefillScopeMessages: messages,
                      onSend: (text, _, {mediaTags = const []}) async =>
                          sent.add(text),
                    ),
                  ),
                ),
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        final composer = find.byType(ComposeBar);
        final container = ProviderScope.containerOf(tester.element(composer));
        final field = find.descendant(
          of: composer,
          matching: find.byType(EditableText),
        );
        final collapsedInput = find.byKey(
          const ValueKey('collapsed-composer-input'),
        );
        final semantics = tester.ensureSemantics();
        await tester.tap(find.text('Message'));
        await tester.pumpAndSettle();
        await tester.enterText(field, 'Immediate');
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        expect(sent, ['Immediate']);
        expect(server.rows, isEmpty);

        Future<void> tapText(String text) async {
          await tester.tap(find.text(text).last);
          await tester.pumpAndSettle();
        }

        Future<void> rowAction(String text) async {
          await tester.tap(find.byTooltip('Scheduled message actions'));
          await tester.pumpAndSettle();
          await tapText(text);
        }

        if (field.evaluate().isEmpty) {
          await tester.tap(find.text('Message'));
          await tester.pumpAndSettle();
        }
        await tester.enterText(field, '**Schedule this**');
        await tester.pumpAndSettle();
        await tester.tap(find.byTooltip('Message delivery options'));
        await tester.pumpAndSettle();
        expect(find.bySemanticsLabel('Schedule message'), findsOneWidget);
        await tapText('Schedule message');
        await tapText('In 30 minutes');
        expect(sent, ['Immediate']);
        final original = server.row;
        final originalEvent = (original['event'] as Map)
            .cast<String, dynamic>();
        expect(originalEvent['tags'], [
          ['h', _channelId],
          ['e', _root, '', 'root'],
          ['e', _parent, '', 'reply'],
        ]);
        final key = composeDraftKey(_channelId, threadHeadId: _parent);
        final drafts = container.read(composeDraftsProvider.notifier);
        expect(drafts.draftFor(key), isNull);
        expect(find.text('View scheduled messages'), findsWidgets);
        await tapText('View scheduled messages');
        expect(find.byType(ActivityPage), findsOneWidget);
        expect(find.textContaining('**Schedule this**'), findsOneWidget);

        await rowAction('Edit');
        await tester.enterText(
          find.byKey(const ValueKey('message-edit-field')),
          '**Schedule edited**',
        );
        await tapText('Save');
        expect(
          (server.row['event'] as Map)['created_at'],
          originalEvent['created_at'],
        );
        expect(find.textContaining('**Schedule edited**'), findsOneWidget);

        await rowAction('Change time');
        await tapText('In 1 hour');
        expect(
          (server.row['event'] as Map)['created_at'],
          greaterThan(originalEvent['created_at'] as int),
        );
        expect((server.row['event'] as Map)['content'], '**Schedule edited**');
        expect((server.row['event'] as Map)['tags'], originalEvent['tags']);

        // A cancel committed at the relay is hidden by list, even if its reply
        // never arrived. The journal must settle the original tuple directly.
        server.loseCancelReply = true;
        await rowAction('Move to drafts');
        expect(drafts.draftFor(key), isNull);
        await tapText('Move to drafts');
        expect(server.rows, isEmpty);
        expect(drafts.draftFor(key), isNull);
        expect(find.text('Cancellation unconfirmed'), findsOneWidget);
        final journal = container
            .read(scheduledQueueProvider)
            .pending
            .values
            .single;
        expect(journal.event.tags, originalEvent['tags']);
        await tapText('Retry');
        final recovered = drafts.draftFor(key)!;
        expect(recovered.text, '**Schedule edited**');
        expect(recovered.threadHeadId, _parent);
        expect(recovered.scheduledEvent?.tags, originalEvent['tags']);
        expect(container.read(scheduledQueueProvider).pending, isEmpty);

        await tester.binding.handlePopRoute();
        await tester.pumpAndSettle();
        expect(find.byType(ActivityPage), findsNothing);
        if (field.evaluate().isEmpty) {
          await tester.tap(collapsedInput);
          await tester.pumpAndSettle();
        }
        expect(
          tester.widget<EditableText>(field).controller.text,
          '**Schedule edited**',
        );
        await tester.showKeyboard(field);
        await tester.sendKeyEvent(LogicalKeyboardKey.enter);
        await tester.pumpAndSettle();
        final posted = relay.published.where((event) => event.kind == 9).single;
        expect(posted.content, '**Schedule edited**');
        expect(posted.tags, originalEvent['tags']);
        expect(drafts.draftFor(key), isNull);

        if (platform == TargetPlatform.android) {
          Future<void> openQueue() async {
            await tester.tap(find.byTooltip('Message delivery options'));
            await tester.pumpAndSettle();
            await tapText('View scheduled messages');
          }

          Future<void> leaveQueue() async {
            await tester.binding.handlePopRoute();
            await tester.pumpAndSettle();
            expect(find.byType(ActivityPage), findsNothing);
          }

          Future<void> attach(String name, {bool sending = false}) async {
            upload.next = name;
            await tester.tap(find.byTooltip('Add attachment').hitTestable());
            if (sending) {
              await tester.pump();
              await tester.pump(const Duration(milliseconds: 200));
              await tester.tap(
                find
                    .byKey(const ValueKey('attachment-menu-item-files'))
                    .hitTestable(),
              );
              await tester.pump();
              await tester.pump(const Duration(milliseconds: 200));
              expect(find.text(name), findsWidgets);
            } else {
              await tester.pumpAndSettle();
              await tapText('Files');
            }
          }

          Future<void> scheduleWithLostReply({
            Future<void> Function()? whileSending,
          }) async {
            server.loseCreateReply = true;
            final started = Completer<void>();
            final release = Completer<void>();
            if (whileSending != null) {
              server.holdCreateReply = (started, release);
            }
            await tester.tap(find.byTooltip('Message delivery options'));
            await tester.pumpAndSettle();
            await tapText('Schedule message');
            if (whileSending == null) {
              await tapText('In 30 minutes');
            } else {
              await tester.tap(find.text('In 30 minutes'));
              await tester.pump();
              await tester.pump(const Duration(milliseconds: 300));
              await started.future;
              await whileSending();
              release.complete();
              await tester.pumpAndSettle();
            }
            expect(
              find.text('Scheduling unconfirmed. Retry in Scheduled.'),
              findsOneWidget,
            );
          }

          final queue = container.read(scheduledQueueProvider.notifier);
          await queue.create(
            text: '@Sam ($_samA) and @Sam ($_samB) mention @Alex',
            tags: [
              ['h', _channelId],
              ['e', _root, '', 'root'],
              ['e', _parent, '', 'reply'],
              ['p', _samA],
              ['mention', _samA],
              ['p', _samB],
              ['mention', _alex],
            ],
            seconds:
                DateTime.now()
                    .add(const Duration(hours: 2))
                    .millisecondsSinceEpoch ~/
                1000,
          );
          await openQueue();
          await rowAction('Move to drafts');
          await tapText('Move to drafts');
          final mentions = drafts.draftFor(key)!.mentions;
          expect(mentions.map((mention) => mention.pubkey), [
            _samA,
            _samB,
            _alex,
          ]);
          await leaveQueue();
          if (field.evaluate().isEmpty) {
            await tester.tap(collapsedInput);
            await tester.pumpAndSettle();
          }
          final editor = tester.widget<EditableText>(field);
          final edited = '${editor.controller.text} today';
          await tester.showKeyboard(field);
          tester.testTextInput.updateEditingValue(
            TextEditingValue(
              text: edited,
              selection: TextSelection.collapsed(offset: edited.length),
            ),
          );
          await tester.pumpAndSettle();
          await tester.sendKeyEvent(LogicalKeyboardKey.enter);
          await tester.pumpAndSettle();
          final mentioned = relay.published.lastWhere(
            (event) => event.kind == 9,
          );
          expect(mentioned.content, endsWith('today'));
          expect(
            mentioned.tags,
            containsAll([
              ['p', _samA],
              ['mention', _samA],
              ['p', _samB],
              ['mention', _alex],
            ]),
          );
          expect(mentioned.tags, isNot(contains(['p', _alex])));

          await attach('first.pdf');
          expect(find.text('first.pdf'), findsOneWidget);
          await scheduleWithLostReply();
          await tapText('View scheduled messages');
          await tapText('Retry');
          await leaveQueue();
          expect(find.text('first.pdf'), findsNothing);
          expect(drafts.draftFor(key), isNull);

          prefill.value = [
            TimelineMessage(
              id: _parent,
              pubkey: relay.pubkey,
              createdAt: 1,
              content: 'Previous reply',
              tags: [
                ['h', _channelId],
                ['p', _agent],
              ],
            ),
          ];
          await tester.pumpAndSettle();
          await attach('prefilled.pdf');
          expect(
            drafts.draftFor(key),
            isNull,
            reason: 'the unchanged prefill is synthetic',
          );
          await scheduleWithLostReply();
          final pendingPrefill = container
              .read(scheduledQueueProvider)
              .pending
              .values
              .single;
          expect(pendingPrefill.source, isNull);
          expect(pendingPrefill.composer?.text, '@Agent ');
          final immediateBefore = sent.length;
          ScaffoldMessenger.of(
            tester.element(composer),
          ).removeCurrentSnackBar();
          await tester.pumpAndSettle();
          await tester.tap(find.byTooltip('Send').hitTestable());
          await tester.pumpAndSettle();
          expect(sent, hasLength(immediateBefore));
          expect(
            find.byType(ActivityPage),
            findsOneWidget,
            reason: 'Send opens pending recovery',
          );
          await tapText('Retry');
          await leaveQueue();
          expect(find.text('prefilled.pdf'), findsNothing);
          prefill.value = null;
          await tester.pumpAndSettle();

          if (field.evaluate().isEmpty) {
            await tester.tap(find.text('Message'));
            await tester.pumpAndSettle();
          }
          await tester.enterText(field, 'Caption');
          await tester.pumpAndSettle();
          await attach('submitted.pdf');
          await scheduleWithLostReply(
            whileSending: () => attach('newer.pdf', sending: true),
          );
          await tapText('View scheduled messages');
          await tapText('Retry');
          await leaveQueue();
          expect(find.text('submitted.pdf'), findsNothing);
          expect(find.text('newer.pdf'), findsOneWidget);
          expect(drafts.draftFor(key)?.text, 'Caption');
        }
        semantics.dispose();
        await tester.pumpWidget(const SizedBox.shrink());
        prefill.dispose();
      },
      variant: TargetPlatformVariant.only(platform),
    );
  }

  testWidgets(
    'recovers exact operations after restart and preserves a colliding draft',
    (tester) async {
      SharedPreferences.setMockInitialValues({});
      final store = _PromotionStore();
      SharedPreferencesStorePlatform.instance = store;
      final prefs = await SharedPreferences.getInstance();
      final identity = FakeRelay();
      final server = _QueueBoundary(identity.pubkey);
      var now = DateTime(2026, 8, 20, 12);
      ProviderContainer reopen() => ProviderContainer(
        overrides: [
          ...server.overrides,
          relayConfigProvider.overrideWith(
            () => _LocalTestConfig(identity.keys.nsec),
          ),
          savedPrefsProvider.overrideWithValue(prefs),
          scheduledClockProvider.overrideWithValue(() => now),
          appForegroundProvider.overrideWith(_AlwaysForeground.new),
        ],
      );
      final first = reopen();
      final key = composeDraftKey(_channelId, threadHeadId: _parent);
      final firstDrafts = first.read(composeDraftsProvider.notifier);
      firstDrafts.save(
        key: key,
        channelId: _channelId,
        threadHeadId: _parent,
        text: 'Original **draft**',
      );
      final queue = first.read(scheduledQueueProvider.notifier);
      final scheduledText =
          'Original **draft**\n![Image](https://example.org/media/image.png)';
      final tags = [
        ['h', _channelId],
        ['e', _root, '', 'root'],
        ['e', _parent, '', 'reply'],
        ['imeta', 'url https://example.org/media/image.png', 'm image/png'],
      ];
      server.loseCreateReply = true;
      await expectLater(
        queue.create(
          text: scheduledText,
          tags: tags,
          seconds:
              now.add(const Duration(minutes: 5)).millisecondsSinceEpoch ~/
              1000,
          source: firstDrafts.draftFor(key),
        ),
        throwsA(isA<http.ClientException>()),
      );
      final id = first.read(scheduledQueueProvider).pending.keys.single;
      final acceptedEvent = server.row['event'];
      expect(firstDrafts.draftFor(key)?.text, 'Original **draft**');
      first.dispose();

      final second = reopen();
      final recovery = second.read(scheduledQueueProvider.notifier);
      now = now.add(
        const Duration(minutes: 10),
      ); // Retry must not mint a new event.
      final edited = second.read(composeDraftsProvider.notifier);
      for (final text in ['Intermediate edit', 'Original **draft**']) {
        edited.save(
          key: key,
          channelId: _channelId,
          threadHeadId: _parent,
          text: text,
        );
      }
      await recovery.retry(id);
      expect(server.row['event'], acceptedEvent);
      expect(
        edited.draftFor(key)?.text,
        'Original **draft**',
        reason: 'a later edit with the same text belongs to the user',
      );
      edited.remove(key);
      await recovery.refresh();
      final row = second.read(scheduledQueueProvider).messages!.single;
      final recovered = ComposeDraft(
        key: key,
        channelId: _channelId,
        threadHeadId: _parent,
        text: row.event.content,
        scheduledEvent: row.event,
        updatedAt: row.event.createdAt,
      );
      server.loseCancelReply = true;
      await expectLater(
        recovery.cancel(row, draft: recovered),
        throwsA(isA<http.ClientException>()),
      );
      expect(server.rows, isEmpty);
      final secondDrafts = second.read(composeDraftsProvider.notifier);
      expect(secondDrafts.draftFor(key), isNull);
      secondDrafts.save(
        key: key,
        channelId: _channelId,
        threadHeadId: _parent,
        text: 'New local draft',
      );
      expect(await secondDrafts.ensurePersisted(), isTrue);
      second.dispose();

      final third = reopen();
      final drafts = third.read(composeDraftsProvider.notifier);
      final restore = third.read(scheduledQueueProvider.notifier);
      server.offline = true;
      final hide = restore.show();
      await restore.refresh();
      expect(third.read(scheduledQueueProvider).cacheOnly, isTrue);
      expect(third.read(scheduledQueueProvider).messages?.single.id, id);
      hide();
      server.offline = false;
      await expectLater(restore.retry(id), throwsA(isA<ScheduledFailure>()));
      expect(drafts.draftFor(key)?.text, 'New local draft');
      expect(third.read(scheduledQueueProvider).pending[id]?.cancelled, isTrue);
      drafts.remove(key);
      final startedWrite = Completer<void>();
      final continueWrite = Completer<bool>();
      store.holdPromotion = (startedWrite, continueWrite);
      final failedWrite = restore.retry(id);
      final observedFailure = expectLater(
        failedWrite,
        throwsA(isA<ScheduledFailure>()),
      );
      await startedWrite.future;
      try {
        expect(
          drafts.draftFor(key),
          isNull,
          reason: 'a staged write cannot expose Send',
        );
      } finally {
        continueWrite.complete(false);
      }
      await observedFailure;
      expect(
        drafts.draftFor(key),
        isNull,
        reason: 'failed writes cannot expose Send',
      );
      await prefs.reload();
      final reopened = reopen();
      expect(reopened.read(composeDraftsProvider), isEmpty);
      expect(
        reopened.read(scheduledQueueProvider).pending[id]?.cancelled,
        isTrue,
      );
      reopened.dispose();

      final secondWrite = Completer<void>();
      final letWriteFinish = Completer<bool>();
      store.holdPromotion = (secondWrite, letWriteFinish);
      final collisionWhileWriting = expectLater(
        restore.retry(id),
        throwsA(isA<ScheduledFailure>()),
      );
      await secondWrite.future;
      drafts.save(
        key: key,
        channelId: _channelId,
        threadHeadId: _parent,
        text: 'Draft typed during promotion',
      );
      letWriteFinish.complete(true);
      await collisionWhileWriting;
      expect(drafts.draftFor(key)?.text, 'Draft typed during promotion');
      await prefs.reload();
      final afterCollision = reopen();
      expect(
        afterCollision.read(composeDraftsProvider).single.text,
        'Draft typed during promotion',
      );
      afterCollision.dispose();
      drafts.remove(key);
      await restore.retry(id);
      expect(drafts.draftFor(key)?.text, scheduledText);
      expect(drafts.draftFor(key)?.scheduledEvent?.tags, tags);
      expect(third.read(scheduledQueueProvider).pending, isEmpty);

      drafts.remove(key);
      server.rebindCreate = true;
      await restore.create(
        text: 'Dispatched while cancelling',
        tags: tags.where((tag) => tag[0] != 'imeta').toList(),
        seconds:
            now.add(const Duration(minutes: 1)).millisecondsSinceEpoch ~/ 1000,
      );
      await restore.refresh();
      final racing = third.read(scheduledQueueProvider).messages!.single;
      server.dispatchBeforeCancel = true;
      await expectLater(
        restore.cancel(
          racing,
          draft: ComposeDraft(
            key: key,
            channelId: _channelId,
            threadHeadId: _parent,
            text: racing.event.content,
            scheduledEvent: racing.event,
            updatedAt: racing.event.createdAt,
          ),
        ),
        throwsA(
          isA<ScheduledFailure>().having(
            (error) => error.message,
            'message',
            'This message was sent.',
          ),
        ),
      );
      expect(drafts.draftFor(key), isNull);
      expect(third.read(scheduledQueueProvider).pending, isEmpty);
      expect(
        third.read(scheduledQueueProvider).messages?.single.status,
        ScheduledStatus.sent,
      );

      final oldResponse = Completer<void>();
      final started = Completer<void>();
      server.holdList = (started, oldResponse);
      final beforeSwitch = restore.refresh();
      await started.future;
      third
          .read(relayConfigProvider.notifier)
          .update(
            baseUrl: 'https://other-relay.example',
            nsec: identity.keys.nsec,
          );
      expect(third.read(scheduledQueueProvider).messages, isNull);
      oldResponse.complete();
      await beforeSwitch;
      expect(
        third.read(scheduledQueueProvider).messages,
        isNull,
        reason: 'a late queue response belongs only to the old community',
      );
      third.dispose();
    },
  );
  test('decodes verified queue bytes on the default isolate', () async {
    SharedPreferences.setMockInitialValues({});
    final prefs = await SharedPreferences.getInstance();
    final identity = FakeRelay();
    final server = _QueueBoundary(identity.pubkey)..inlineCodec = false;
    final scope = ProviderContainer(
      overrides: [
        ...server.overrides,
        relayConfigProvider.overrideWith(
          () => _LocalTestConfig(identity.keys.nsec),
        ),
        savedPrefsProvider.overrideWithValue(prefs),
        appForegroundProvider.overrideWith(_AlwaysForeground.new),
      ],
    );
    addTearDown(scope.dispose);
    final run = scope.read(scheduledCodecProvider);
    expect(await run(_currentIsolatePort), isNot(Isolate.current.controlPort));
    final queue = scope.read(scheduledQueueProvider.notifier);
    await queue.create(
      text: 'Decoded off the UI isolate',
      tags: [
        ['h', _channelId],
      ],
      seconds:
          DateTime.now().add(const Duration(hours: 1)).millisecondsSinceEpoch ~/
          1000,
    );
    await queue.refresh();
    expect(
      scope.read(scheduledQueueProvider).messages?.single.event.content,
      'Decoded off the UI isolate',
    );
    expect(scope.read(scheduledQueueProvider).readFailed, isFalse);
  });
}

SendPort _currentIsolatePort() => Isolate.current.controlPort;

class _Resumed extends AppLifecycleNotifier {
  @override
  AppLifecycleState build() => AppLifecycleState.resumed;
}

class _SoloActivity extends ObserverRelayNotifier {
  @override
  ObserverRelayState build() => const ObserverRelayState.initial();

  void setTurn({required int seq, required bool running}) {
    state = ObserverRelayState(
      connection: ObserverConnectionState.open,
      framesByAgent: {
        _agent: [
          ObserverFrame(
            seq: seq,
            timestamp: DateTime.utc(2026, 1, 1, 0, 0, seq).toIso8601String(),
            kind: running ? 'turn_started' : 'turn_completed',
            channelId: _channelId,
          ),
        ],
      },
    );
  }
}

class _ChannelDirectory extends ChannelsNotifier {
  _ChannelDirectory(this.channel);
  final Channel channel;

  @override
  Future<List<Channel>> build() async => [channel];
}

class _QueueBoundary {
  _QueueBoundary(this.owner);

  final String owner;
  final rows = <String, Map<String, dynamic>>{};
  final tombstones = <String, int>{};
  final proofs = <String>{};
  bool inlineCodec = true;
  bool offline = false;
  bool dispatchBeforeCancel = false;
  bool rebindCreate = false;
  (Completer<void>, Completer<void>)? holdList;
  (Completer<void>, Completer<void>)? holdCreateReply;
  bool loseCreateReply = false;
  bool loseCancelReply = false;
  Map<String, dynamic> get row => rows.values.single;

  List<Override> get overrides => [
    if (inlineCodec)
      scheduledCodecProvider.overrideWithValue(<T>(work) async => work()),
    relayInformationClientProvider.overrideWith((ref) {
      final client = MockClient(
        (request) async => http.Response(
          jsonEncode({
            'supported_extensions': ['buzz-scheduled-messages-v1'],
          }),
          200,
        ),
      );
      ref.onDispose(client.close);
      return client;
    }),
    hostedHttpClientFactoryProvider.overrideWithValue(
      ({traffic = HttpTraffic.api}) => MockClient(request),
    ),
  ];

  Future<http.Response> request(http.Request request) async {
    expect(request.url.path, '/scheduled-messages');
    final token = request.headers['Authorization']!.split(' ').last;
    final proof = verifiedNostrEventFromJson(utf8.decode(base64Decode(token)));
    expect(proof.pubkey, owner);
    expect(proofs.add(proof.id), isTrue, reason: 'proofs are fresh on retry');
    expect(proof.kind, 27235);
    expect(
      proof.tags,
      containsAll([
        ['method', 'POST'],
        ['u', request.url.toString()],
        ['payload', sha256.convert(request.bodyBytes).toString()],
      ]),
    );
    if (offline) throw http.ClientException('Offline');
    final body = jsonDecode(request.body) as Map<String, dynamic>;
    final String action = body['action'];
    final id = body['id'] as String?;
    final revision = body['revision'] as int?;
    if (action == 'list') {
      if (holdList case (final started, final hold)) {
        holdList = null;
        started.complete();
        await hold.future;
      }
      return _response({'messages': rows.values.toList()});
    }
    if (action == 'cancel') {
      if (dispatchBeforeCancel) {
        dispatchBeforeCancel = false;
        rows[id]!['status'] = 'sent';
        return http.Response('{}', 409);
      }
      if (tombstones[id] != revision) {
        expect(rows[id]?['revision'], revision);
        rows.remove(id);
        tombstones[id!] = revision!;
        if (loseCancelReply) {
          loseCancelReply = false;
          throw http.ClientException('Lost acknowledgement');
        }
      }
    } else {
      final event = verifiedNostrEventFromJson(jsonEncode(body['event']));
      expect(event.pubkey, owner);
      final previous = rows[id];
      if (action == 'create' && previous != null) {
        expect(previous['event'], body['event']);
        return _response({'accepted': true});
      }
      expect(
        action == 'create'
            ? rows[id] == null
            : rows[id]?['revision'] == revision,
        isTrue,
      );
      final queueId = rebindCreate
          ? 'de1a0000-aaaa-bbbb-cccc-123456789012'
          : id!;
      rows[queueId] = {
        'id': queueId,
        'revision': (revision ?? 0) + 1,
        'event': body['event'],
        'send_at': event.createdAt,
        'status': 'scheduled',
      };
    }
    if (rebindCreate) {
      rebindCreate = false;
      return http.Response('{}', 409);
    }
    final createGate = holdCreateReply;
    if (action == 'create' && createGate != null) {
      final (started, release) = createGate;
      holdCreateReply = null;
      started.complete();
      await release.future;
    }
    if (action == 'create' && loseCreateReply) {
      loseCreateReply = false;
      throw http.ClientException('Lost acknowledgement');
    }
    return _response({'accepted': true});
  }

  http.Response _response(Map<String, dynamic> body) =>
      http.Response(jsonEncode(body), 200);
}

class _LocalTestConfig extends RelayConfigNotifier {
  _LocalTestConfig(this.nsec);
  final String nsec;

  @override
  RelayConfig build() => RelayConfig(baseUrl: 'https://relay.test', nsec: nsec);
}

class _AlwaysForeground extends AppForegroundNotifier {
  @override
  bool build() => true;
}

class _PromotionStore extends InMemorySharedPreferencesStore {
  _PromotionStore() : super.empty();
  (Completer<void>, Completer<bool>)? holdPromotion;

  @override
  Future<bool> setValue(String type, String key, Object value) async {
    final held = holdPromotion;
    if (held != null &&
        key.contains('compose_drafts_v1:') &&
        value.toString().contains('"transfers"')) {
      final (started, proceed) = held;
      holdPromotion = null;
      started.complete();
      if (!await proceed.future) return false;
    }
    return super.setValue(type, key, value);
  }
}

class _AttachmentUpload extends MediaUploadService {
  _AttachmentUpload()
    : super(
        baseUrl: 'https://relay.test',
        nsec: null,
        pickGalleryImage: () async => null,
        pickGalleryVideo: () async => null,
      );
  String? next;

  @override
  Future<XFile?> pickAttachmentFile() async => XFile.fromData(
    Uint8List.fromList([1]),
    path: '/test/$next',
    mimeType: 'application/pdf',
  );

  @override
  Future<BlobDescriptor> uploadFile(
    XFile file, {
    ValueChanged<double>? onProgress,
    UploadCancellationToken? cancellationToken,
  }) async => BlobDescriptor(
    url: 'https://relay.test/media/${file.name}',
    sha256: 'd' * 64,
    size: 1,
    type: 'application/pdf',
    uploaded: 1,
    filename: file.name,
  );
}
